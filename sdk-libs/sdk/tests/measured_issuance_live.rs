//! Opt-in native measured issuance and Rust-only blackout exits on a disposable Localnet.
#![cfg(feature = "solana-rpc")]

use std::{
    env,
    error::Error,
    fs,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use custom_ring_interface::actual_output::MEASURED_NOTE_RING_DATA_HASH;
use custom_ring_sdk::{
    build_settle_actual_output_instruction, prepare_actual_output_descriptor,
    ActualOutputDescriptorParams, ActualOutputSettlementParams, CustomRing, CustomRingMerge,
    CustomRingTransfer, CustomRingTransferInput, DepositAsset, DepositSplAccounts, MergeProofInput,
    RingClient, RingMergeOperation, RingSubmission, SettledSubmission,
};
use serde::{Deserialize, Serialize};
use solana_address::Address;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::Instruction;
use solana_instruction_error::InstructionError;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::config::RpcSendTransactionConfig;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction_error::TransactionError;
use spr_api::BlockingRuntime;
use spr_client::{
    compile_message, fetch_spl_asset_registrations, sign_transaction, AsyncProverClient,
    AsyncSprClient, Blocking, ComputeBudgetConfig, IndexerRpcConfig, Rpc, SolanaRpc, SprIndexer,
};
use spr_interface::{
    pda, PROGRAM_ID_PUBKEY, SOL_INTERFACE, SPL_TOKEN_2022_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID,
};
use spr_keypair::{ShieldedKeypair, SigningKey};
use spr_program::{
    instruction::{
        CreateAssociatedTokenAccount, CreateSplInterface, TransactInterfaceTransferAccounts,
        TransactSolTransferAccounts, TransactSplWithdrawalAccounts,
    },
    ADDRESS_TREE_ID,
};
use spr_transaction::{instructions::transact::ConfidentialTransaction, WalletUtxo, SOL_MINT};
use zeroize::Zeroizing;
use zolana_ring_client::{AnonymousSync, AnonymousWallet, ViewingHistory};
use zolana_ring_keys::{ListSaltHolder, RingAddress, RotatingRingKeys};
use zolana_ring_policy::Member;
use zolana_ring_transaction::RingAssets;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Client = RingClient<Blocking<SolanaRpc>, Blocking<SprIndexer>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    genesis_hash: String,
    ring_program: String,
    tree: String,
    #[serde(flatten)]
    primary: Network,
    closed_services: Vec<String>,
    owner_file: PathBuf,
    payer_file: PathBuf,
    exit_payer_file: PathBuf,
    asset_file: PathBuf,
    issue_evidence_file: PathBuf,
    exit_evidence_file: PathBuf,
    independent_network_file: PathBuf,
    mixed_sol: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    rpc_url: String,
    indexer_url: String,
    prover_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenMints {
    classic: String,
    metadata: String,
    zero_fee: String,
}

#[derive(Clone, Copy)]
struct Asset {
    name: &'static str,
    mint: Address,
    token_program: Option<Address>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DepositReceipt {
    asset: String,
    mint: String,
    amount: String,
    settlement_signature: String,
    slot: String,
    minimum_failure_signature: String,
    replay_signature: String,
    measured_commitment: String,
    spend_nullifier: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IssuanceEvidence {
    genesis_hash: String,
    ring_program: String,
    holder: String,
    payer: String,
    deposits: Vec<DepositReceipt>,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn fixture() -> Result<Fixture> {
    read_json(Path::new(&env::var("RING_MEASURED_RUST_CONTEXT")?))
}

fn loopback_port(url: &str) -> Result<u16> {
    let parsed: http::Uri = url.parse()?;
    assert_eq!(parsed.scheme_str(), Some("http"));
    assert_eq!(parsed.host(), Some("127.0.0.1"));
    assert!(matches!(parsed.path(), "" | "/") && parsed.query().is_none());
    Ok(parsed.port_u16().ok_or("missing loopback port")?)
}

fn chain_client(fixture: &Fixture, network: &Network) -> Result<Client> {
    for url in [&network.rpc_url, &network.indexer_url, &network.prover_url] {
        loopback_port(url)?;
    }
    let rpc = SolanaRpc::with_client(RpcClient::new_with_commitment(
        network.rpc_url.clone(),
        CommitmentConfig::finalized(),
    ));
    let genesis = rpc.client().get_genesis_hash()?.to_string();
    assert_eq!(genesis, fixture.genesis_hash);
    assert_ne!(genesis, "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d");
    assert!(!genesis.starts_with("EtWTRAB"));
    assert!(!genesis.starts_with("4uhcVJyU"));
    let chain = AsyncSprClient::new(
        Blocking::new(rpc),
        Blocking::new(SprIndexer::new(&network.indexer_url)),
        AsyncProverClient::new(network.prover_url.clone()),
    );
    Ok(RingClient::new(
        chain,
        AsyncProverClient::new(network.prover_url.clone()),
    ))
}

fn keypair(path: &Path) -> Result<ShieldedKeypair> {
    let source = Zeroizing::new(fs::read(path)?);
    let bytes = Zeroizing::new(serde_json::from_slice::<Vec<u8>>(&source)?);
    assert_eq!(bytes.len(), 64);
    let seed = Zeroizing::new(<[u8; 32]>::try_from(&bytes[..32])?);
    let keys = ShieldedKeypair::from_keypair(SigningKey::from_ed25519_bytes(&seed))?;
    assert_eq!(keys.pubkey().as_array(), &bytes[32..]);
    Ok(keys)
}

fn assets(fixture: &Fixture) -> Result<[Asset; 4]> {
    let mints: TokenMints = read_json(&fixture.asset_file)?;
    let token_2022 = Address::new_from_array(SPL_TOKEN_2022_PROGRAM_ID);
    Ok([
        Asset {
            name: "SOL",
            mint: SOL_MINT,
            token_program: None,
        },
        Asset {
            name: "classic SPL",
            mint: mints.classic.parse()?,
            token_program: Some(Address::new_from_array(SPL_TOKEN_PROGRAM_ID)),
        },
        Asset {
            name: "Token-2022 metadata",
            mint: mints.metadata.parse()?,
            token_program: Some(token_2022),
        },
        Asset {
            name: "Token-2022 zero transfer fee",
            mint: mints.zero_fee.parse()?,
            token_program: Some(token_2022),
        },
    ])
}

impl Asset {
    fn vault(self) -> Address {
        if self.token_program.is_some() {
            pda::spl_interface(&self.mint)
        } else {
            Address::new_from_array(SOL_INTERFACE)
        }
    }

    fn balance(self, rpc: &SolanaRpc, account: Address) -> Result<u64> {
        if self.token_program.is_some() {
            Ok(rpc
                .client()
                .get_token_account_balance(&account)?
                .amount
                .parse()?)
        } else {
            Ok(rpc.get_balance(account)?)
        }
    }

    fn ata(self, payer: Address, owner: Address) -> Option<CreateAssociatedTokenAccount> {
        Some(CreateAssociatedTokenAccount {
            payer,
            owner,
            mint: self.mint,
            token_program: self.token_program?,
        })
    }
}

fn finalized(
    rpc: &SolanaRpc,
    signature: &Signature,
) -> Result<std::result::Result<(), TransactionError>> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(status) = rpc
            .client()
            .get_signature_status_with_commitment(signature, CommitmentConfig::finalized())?
        {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("transaction {signature} did not finalize").into())
}

fn land(
    rpc: &SolanaRpc,
    payer: &ShieldedKeypair,
    instructions: &[Instruction],
    signers: &[&dyn Signer],
    compute_limit: u32,
) -> Result<Signature> {
    let (blockhash, _) = rpc
        .client()
        .get_latest_blockhash_with_commitment(CommitmentConfig::finalized())?;
    let message = compile_message(
        &payer.pubkey(),
        instructions,
        blockhash,
        ComputeBudgetConfig::new(compute_limit),
    )?;
    let transaction = sign_transaction(message, signers)?;
    Ok(rpc.send_transaction_with_config(
        &transaction,
        RpcSendTransactionConfig {
            skip_preflight: true,
            preflight_commitment: Some(CommitmentConfig::finalized().commitment),
            ..RpcSendTransactionConfig::default()
        },
    )?)
}

fn scan(
    runtime: &BlockingRuntime,
    client: &Client,
    ring: CustomRing,
    keys: &RotatingRingKeys,
) -> Result<AnonymousWallet> {
    let chain = client.zolana();
    let rpc = chain.rpc().inner();
    let assets = RingAssets::new(fetch_spl_asset_registrations(rpc, None)?)?;
    let history =
        ViewingHistory::new(keys.identity_viewing_pubkey(), 0).with_ring(ring.program_id(), None);
    let mut wallet = AnonymousWallet::new(history);
    runtime.block_on(async {
        let scanned = AnonymousSync::new(keys, &assets)
            .with_indexer_config(IndexerRpcConfig::at_slot(rpc.get_slot()?))
            .with_measured_origin(chain.rpc())
            .fetch_wallet(chain.indexer(), &wallet)
            .await?;
        wallet.absorb(scanned)?;
        wallet.require_complete()?;
        Ok::<_, Box<dyn Error>>(())
    })?;
    Ok(wallet)
}

fn note_for(wallet: &AnonymousWallet, mint: Address, amount: u64) -> Result<&WalletUtxo> {
    let mut matching = wallet
        .funding_notes()
        .filter(|note| note.utxo.amount == amount && note.utxo.asset.asset == mint);
    let note = matching.next().ok_or("expected funding note missing")?;
    assert!(matching.next().is_none());
    Ok(note)
}

fn check_measured_note(note: &WalletUtxo, owner: &ShieldedKeypair) -> Result<()> {
    let marker = &MEASURED_NOTE_RING_DATA_HASH;
    assert_eq!(note.ring_data_hash.as_ref(), Some(marker));
    assert_eq!(
        note.utxo
            .hash(&note.nullifier_pubkey, &[0; 32], marker, note.tree_id)?,
        note.utxo_hash
    );
    assert_ne!(
        note.utxo
            .hash(&note.nullifier_pubkey, &[0; 32], &[0; 32], note.tree_id)?,
        note.utxo_hash
    );
    assert_eq!(
        note.utxo.nullifier(&note.utxo_hash, &owner.nullifier_key)?,
        note.nullifier
    );
    Ok(())
}

struct TestClient {
    client: Client,
    runtime: BlockingRuntime,
    ring: CustomRing,
    tree: Address,
    owner: ShieldedKeypair,
    keys: RotatingRingKeys,
    payer: ShieldedKeypair,
}

impl TestClient {
    fn new(fixture: &Fixture, network: &Network, payer_file: &Path) -> Result<Self> {
        let owner = keypair(&fixture.owner_file)?;
        let payer = keypair(payer_file)?;
        assert_ne!(owner.pubkey(), payer.pubkey());
        let keys = RotatingRingKeys::new(&owner)?;
        let tree = fixture.tree.parse()?;
        assert_eq!(tree, pda::tree(0));
        Ok(Self {
            client: chain_client(fixture, network)?,
            runtime: BlockingRuntime::new(),
            ring: CustomRing::new(fixture.ring_program.parse()?),
            tree,
            owner,
            keys,
            payer,
        })
    }

    fn rpc(&self) -> &SolanaRpc {
        self.client.zolana().rpc().inner()
    }

    fn scan(&self) -> Result<AnonymousWallet> {
        scan(&self.runtime, &self.client, self.ring, &self.keys)
    }

    fn issue(&self, asset: Asset, amount: u64) -> Result<DepositReceipt> {
        let rpc = self.rpc();
        let payer = &self.payer;
        let execution = ShieldedKeypair::new_ed25519()?;
        assert_ne!(self.owner.pubkey(), execution.pubkey());
        let recipient = RingAddress {
            recipient: self.owner.shielded_address()?,
            ring_program_id: self.ring.program_id(),
            list_salt: self.owner.list_salt(&self.ring.program_id())?,
        };
        let vault = asset.vault();
        let (source, deposit_asset, funding, keep_lamports) =
            if let Some(ata) = asset.ata(payer.pubkey(), execution.pubkey()) {
                let token_program = ata.token_program;
                let source = ata.address();
                let mut setup = vec![];
                if rpc
                    .client()
                    .get_account_with_commitment(&vault, CommitmentConfig::finalized())?
                    .value
                    .is_none()
                {
                    setup.push(
                        CreateSplInterface {
                            authority: payer.pubkey(),
                            mint: asset.mint,
                            token_program,
                        }
                        .instruction(),
                    );
                }
                setup.push(ata.instruction());
                finalized(rpc, &land(rpc, payer, &setup, &[payer], 300_000)?)??;
                let inventory = asset
                    .ata(payer.pubkey(), payer.pubkey())
                    .ok_or("missing sponsor inventory")?;
                let fund = spl_token_2022_interface::instruction::transfer_checked(
                    &token_program,
                    &inventory.address(),
                    &asset.mint,
                    &source,
                    &payer.pubkey(),
                    &[],
                    amount,
                    0,
                )?;
                (
                    source,
                    DepositAsset::Spl(DepositSplAccounts {
                        mint: asset.mint,
                        user_token: source,
                        token_program,
                    }),
                    fund,
                    0,
                )
            } else {
                let keep_lamports = 1_000_000;
                let funding = solana_system_interface::instruction::transfer(
                    &payer.pubkey(),
                    &execution.pubkey(),
                    amount + keep_lamports,
                );
                (
                    execution.pubkey(),
                    DepositAsset::Sol,
                    funding,
                    keep_lamports,
                )
            };
        let source_before = asset.balance(rpc, source)?;
        let vault_before = asset.balance(rpc, vault)?;
        assert_eq!(source_before, 0);
        let descriptor = self.runtime.block_on(prepare_actual_output_descriptor(
            &self.client,
            ActualOutputDescriptorParams {
                ring: self.ring,
                recipient: &recipient,
                output_tree: self.tree,
                asset: deposit_asset,
                authority: execution.pubkey(),
                reservation_payer: payer.pubkey(),
            },
        ))?;
        assert_eq!(asset.balance(rpc, source)?, source_before);
        assert_eq!(asset.balance(rpc, vault)?, vault_before);
        let settlement = |minimum_output| {
            build_settle_actual_output_instruction(ActualOutputSettlementParams {
                descriptor: &descriptor,
                authority: execution.pubkey(),
                reservation_payer: payer.pubkey(),
                asset: deposit_asset,
                minimum_output,
                keep_lamports,
            })
        };
        let correct = settlement(amount)?;
        assert!([&funding, &correct].iter().all(|ix| ix
            .accounts
            .iter()
            .all(|meta| meta.pubkey != self.owner.pubkey())));
        let address_tree = pda::tree(ADDRESS_TREE_ID);
        let tree_position = correct
            .accounts
            .iter()
            .position(|meta| meta.pubkey == address_tree)
            .ok_or("address tree missing")?;
        let reservation = correct.accounts[tree_position + 1].pubkey;
        let state = || -> Result<_> {
            Ok((
                asset.balance(rpc, source)?,
                asset.balance(rpc, vault)?,
                rpc.client().get_account_data(&self.tree)?,
                rpc.client().get_account_data(&address_tree)?,
                rpc.client()
                    .get_account_with_commitment(&reservation, CommitmentConfig::finalized())?
                    .value,
            ))
        };
        let before = state()?;
        assert!(before.4.is_none());
        let minimum_failure = land(
            rpc,
            payer,
            &[funding.clone(), settlement(amount + 1)?],
            &[payer, &execution],
            1_400_000,
        )?;
        assert_eq!(
            finalized(rpc, &minimum_failure)?,
            Err(TransactionError::InstructionError(
                1,
                InstructionError::Custom(8242)
            ))
        );
        assert_eq!(state()?, before);
        let signature = land(
            rpc,
            payer,
            &[funding.clone(), correct],
            &[payer, &execution],
            1_400_000,
        )?;
        let slot = signature_slot(rpc, &signature)?;
        let after = state()?;
        assert_eq!(after.0, keep_lamports);
        assert_eq!(after.1 - before.1, amount);
        assert_ne!(after.2, before.2);
        assert_ne!(after.3, before.3);
        let reservation_account = after
            .4
            .as_ref()
            .ok_or("reservation missing after settlement")?;
        assert_eq!(reservation_account.owner, PROGRAM_ID_PUBKEY);
        assert_eq!(reservation_account.data.len(), 11);
        let replay = land(
            rpc,
            payer,
            &[funding, settlement(amount - 1)?],
            &[payer, &execution],
            1_400_000,
        )?;
        assert_ne!(replay, signature);
        assert_eq!(
            finalized(rpc, &replay)?,
            Err(TransactionError::InstructionError(
                1,
                InstructionError::Custom(7043)
            ))
        );
        assert_eq!(state()?, after);
        let wallet = self.scan()?;
        let note = note_for(&wallet, asset.mint, amount)?;
        check_measured_note(note, &self.owner)?;
        Ok(DepositReceipt {
            asset: asset.name.into(),
            mint: asset.mint.to_string(),
            amount: amount.to_string(),
            settlement_signature: signature.to_string(),
            slot: slot.to_string(),
            minimum_failure_signature: minimum_failure.to_string(),
            replay_signature: replay.to_string(),
            measured_commitment: hex::encode(note.utxo_hash),
            spend_nullifier: hex::encode(note.nullifier),
        })
    }

    fn exit(&self, asset: Asset, note: &WalletUtxo, credit: u64) -> Result<serde_json::Value> {
        let payer = &self.payer;
        let rpc = self.rpc();
        let destination = ShieldedKeypair::new_ed25519()?.pubkey();
        let mut transaction = ConfidentialTransaction::new_with_ring(
            vec![note.clone()],
            payer.pubkey(),
            self.ring.program_id(),
        )?
        .with_output_tree_id(note.tree_id)?;
        let vault = asset.vault();
        let (destination_account, settlement) = if let Some(ata) =
            asset.ata(payer.pubkey(), destination)
        {
            finalized(
                rpc,
                &land(rpc, payer, &[ata.instruction()], &[payer], 200_000)?,
            )??;
            transaction.withdraw(asset.mint, credit, ata.address())?;
            (
                ata.address(),
                TransactInterfaceTransferAccounts::SplWithdrawal(TransactSplWithdrawalAccounts {
                    mint: asset.mint,
                    spl_interface: vault,
                    user_token_account: ata.address(),
                    token_program: ata.token_program,
                }),
            )
        } else {
            transaction.withdraw_sol(credit, destination)?;
            (
                destination,
                TransactInterfaceTransferAccounts::Sol(TransactSolTransferAccounts {
                    recipient: destination,
                }),
            )
        };
        let transfer = CustomRingTransfer::new(CustomRingTransferInput {
            ring: self.ring,
            sender: &self.keys,
            nullifier_key: Some(&self.owner.nullifier_key),
            transaction,
        })
        .with_list_salt(
            Member::from_bytes(self.owner.signing_pubkey().owner_proof_input_hash()?)?,
            self.owner.list_salt(&self.ring.program_id())?,
        )
        .with_interface_transfer_accounts(vec![settlement])
        .with_anonymous_signer(&self.owner.signing_key);
        let transfer = if asset.token_program.is_some() {
            transfer.with_exit_token_owner(destination)
        } else {
            transfer
        };
        let before_vault = asset.balance(rpc, vault)?;
        let before_destination = asset.balance(rpc, destination_account)?;
        let mut submission = RingSubmission::new(transfer);
        let result = self.runtime.block_on(async {
            submission.prove(&self.client, payer, &[]).await?;
            submission
                .send_until_settled(&self.client, payer, &[])
                .await
        })?;
        let SettledSubmission::Confirmed { signature, .. } = result else {
            return Err(format!("native withdrawal failed: {result:?}").into());
        };
        let slot = signature_slot(rpc, &signature)?;
        assert_eq!(before_vault - asset.balance(rpc, vault)?, credit);
        assert_eq!(
            asset.balance(rpc, destination_account)? - before_destination,
            credit
        );
        Ok(serde_json::json!({
            "kind": "withdrawal", "asset": asset.name, "mint": asset.mint.to_string(),
            "signature": signature.to_string(), "slot": slot.to_string(), "amount": credit.to_string(),
        }))
    }

    fn merge(&self, notes: Vec<WalletUtxo>, amount: u64) -> Result<serde_json::Value> {
        assert_eq!(notes.len(), 2);
        assert_eq!(
            notes
                .iter()
                .filter(|note| note.ring_data_hash == Some(MEASURED_NOTE_RING_DATA_HASH))
                .count(),
            1
        );
        let tree_id = notes[0].tree_id;
        let prepared = CustomRingMerge::new(self.ring, notes, None)?
            .with_output_tree_id(tree_id)
            .encrypt(&self.owner)?;
        let input = MergeProofInput {
            nullifier_key: self.owner.nullifier_key.clone(),
            input_tree: self.tree,
            output_tree: self.tree,
        };
        let mut submission = RingSubmission::new(RingMergeOperation::new(prepared, input));
        let result = self.runtime.block_on(async {
            submission.prove(&self.client, &self.payer, &[]).await?;
            submission
                .send_until_settled(&self.client, &self.payer, &[])
                .await
        })?;
        let SettledSubmission::Confirmed { signature, .. } = result else {
            return Err(format!("native merge failed: {result:?}").into());
        };
        let slot = signature_slot(self.rpc(), &signature)?;
        let cold = self.scan()?;
        let merged = note_for(&cold, SOL_MINT, amount)?;
        assert!(merged.ring_data_hash.is_none_or(|hash| hash == [0; 32]));
        assert_eq!(cold.balances()[&SOL_MINT].spendable, amount);
        Ok(serde_json::json!({
            "kind": "mixed merge", "signature": signature.to_string(), "slot": slot.to_string(),
            "amount": amount.to_string(), "commitment": hex::encode(merged.utxo_hash),
        }))
    }
}

fn signature_slot(rpc: &SolanaRpc, signature: &Signature) -> Result<u64> {
    finalized(rpc, signature)??;
    let statuses = rpc
        .client()
        .get_signature_statuses_with_history(&[*signature])?;
    Ok(statuses
        .value
        .into_iter()
        .next()
        .flatten()
        .ok_or("missing finalized signature")?
        .slot)
}

#[test]
#[ignore = "requires a pinned disposable Localnet fixture and stock proving keys"]
fn native_issue() -> Result<()> {
    let fixture = fixture()?;
    let issuer = TestClient::new(&fixture, &fixture.primary, &fixture.payer_file)?;
    assert!(issuer
        .scan()?
        .funding_notes()
        .all(|note| note.utxo.amount == 0));
    let mut deposits = Vec::new();
    for (asset, amount) in assets(&fixture)?
        .into_iter()
        .zip([2_000_000, 2_300, 2_600, 2_900])
    {
        let deposit = issuer.issue(asset, amount)?;
        println!("{}", serde_json::to_string(&deposit)?);
        deposits.push(deposit);
    }
    if fixture.mixed_sol {
        let deposit = issuer.issue(assets(&fixture)?[0], 2_200_000)?;
        println!("{}", serde_json::to_string(&deposit)?);
        deposits.push(deposit);
    }
    let evidence = IssuanceEvidence {
        genesis_hash: fixture.genesis_hash,
        ring_program: fixture.ring_program,
        holder: issuer.owner.pubkey().to_string(),
        payer: issuer.payer.pubkey().to_string(),
        deposits,
    };
    fs::write(
        fixture.issue_evidence_file,
        serde_json::to_vec_pretty(&evidence)?,
    )?;
    Ok(())
}

#[test]
#[ignore = "requires native_issue and isolated, independently replayed services after blackout"]
fn native_recover_and_exit() -> Result<()> {
    let fixture = fixture()?;
    assert!(fixture.mixed_sol);
    let network: Network = read_json(&fixture.independent_network_file)?;
    assert_eq!(network.rpc_url, fixture.primary.rpc_url);
    assert_ne!(network.indexer_url, fixture.primary.indexer_url);
    assert_ne!(network.prover_url, fixture.primary.prover_url);
    for service in &fixture.closed_services {
        let port = loopback_port(service)?;
        let origin: SocketAddr = ([127, 0, 0, 1], port).into();
        assert!(TcpStream::connect_timeout(&origin, Duration::from_secs(2)).is_err());
    }
    let recovery = TestClient::new(&fixture, &network, &fixture.exit_payer_file)?;
    let evidence: IssuanceEvidence = read_json(&fixture.issue_evidence_file)?;
    assert_eq!(evidence.genesis_hash, fixture.genesis_hash);
    assert_eq!(evidence.ring_program, fixture.ring_program);
    assert_eq!(evidence.holder, recovery.owner.pubkey().to_string());
    assert_ne!(evidence.payer, recovery.payer.pubkey().to_string());
    let cold = recovery.scan()?;
    assert_eq!(
        cold.funding_notes().filter(|n| n.utxo.amount > 0).count(),
        evidence.deposits.len()
    );
    for deposit in &evidence.deposits {
        let note = note_for(&cold, deposit.mint.parse()?, deposit.amount.parse()?)?;
        check_measured_note(note, &recovery.owner)?;
        assert_eq!(hex::encode(note.utxo_hash), deposit.measured_commitment);
        assert_eq!(hex::encode(note.nullifier), deposit.spend_nullifier);
    }
    let assets = assets(&fixture)?;
    let mut exits = Vec::new();
    let sol = assets[0];
    exits.push(recovery.exit(sol, note_for(&cold, SOL_MINT, 2_000_000)?, 900_000)?);
    let changed = recovery.scan()?;
    let change = note_for(&changed, SOL_MINT, 1_100_000)?;
    assert!(change.ring_data_hash.is_none_or(|hash| hash == [0; 32]));
    let measured = note_for(&changed, SOL_MINT, 2_200_000)?;
    exits.push(recovery.merge(vec![change.clone(), measured.clone()], 3_300_000)?);
    let merged = recovery.scan()?;
    exits.push(recovery.exit(sol, note_for(&merged, SOL_MINT, 3_300_000)?, 3_300_000)?);
    for (asset, amount) in assets[1..].iter().copied().zip([2_300, 2_600, 2_900]) {
        let cold = recovery.scan()?;
        exits.push(recovery.exit(asset, note_for(&cold, asset.mint, amount)?, amount / 2)?);
        let changed = recovery.scan()?;
        let change = note_for(&changed, asset.mint, amount / 2)?;
        assert!(change.ring_data_hash.is_none_or(|hash| hash == [0; 32]));
        exits.push(recovery.exit(asset, change, amount / 2)?);
    }
    assert!(recovery
        .scan()?
        .funding_notes()
        .all(|note| note.utxo.amount == 0));
    let result = serde_json::json!({
        "genesisHash": fixture.genesis_hash,
        "holder": evidence.holder,
        "issuedNotesRecovered": evidence.deposits.len(),
        "closedPrimaryServices": fixture.closed_services.len(),
        "withdrawalsAndMerge": exits,
    });
    fs::write(
        fixture.exit_evidence_file,
        serde_json::to_vec_pretty(&result)?,
    )?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
