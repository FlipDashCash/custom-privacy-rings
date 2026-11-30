//! Opt-in native measured issuance and Rust-only blackout exits on a disposable Localnet.
#![cfg(all(feature = "proofs", feature = "solana-rpc"))]

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    fs,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use custom_ring_interface::actual_output::{ActualOutputIxData, MEASURED_NOTE_RING_DATA_HASH};
use serde::{Deserialize, Serialize};
use solana_address::Address;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_instruction_error::InstructionError;
use solana_rpc_client::{
    nonblocking::rpc_client::RpcClient as AsyncRpcClient, rpc_client::RpcClient,
};
use solana_rpc_client_api::config::{RpcSendTransactionConfig, RpcTransactionConfig};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction_error::TransactionError;
use solana_transaction_status_client_types::{EncodedTransaction, UiTransactionEncoding};
use spr_api::BlockingRuntime;
use spr_client::{
    compile_message, fetch_spl_asset_registrations, sign_transaction, AsyncProverClient,
    AsyncSprClient, Blocking, ComputeBudgetConfig, IndexerRpcConfig, Rpc, SolanaRpc, SprIndexer,
};
use spr_interface::{
    pda, PROGRAM_ID_PUBKEY, SOL_INTERFACE, SPL_TOKEN_2022_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID,
    ZERO_NULLIFIER_PUBKEY,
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
use zolana_ring_client::{
    build_settle_actual_output_instruction, prepare_actual_output_descriptor,
    ActualOutputDescriptorParams, ActualOutputSettlementParams, CustomRing, CustomRingMerge,
    CustomRingTransfer, CustomRingTransferInput, DepositAsset, DepositSplAccounts, MergeProofInput,
    RingClient, RingMergeOperation, RingSubmission, SettledSubmission,
};
use zolana_ring_client::{
    AnonymousSync, AnonymousWallet, FinalizedRpcOrigin, NoteState, RecoveryStatus,
    RingConfidentialScan, RingWalletSources, ViewingHistory, FINALIZED_ORIGIN_TRANSACTION_CONFIG,
};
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
    prepare_elapsed_ms: u128,
    serialized_bytes: usize,
    accounts: usize,
    proof_count: u8,
    compute_units: u64,
    network_fee_lamports: u64,
    reservation_lamports: u64,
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

fn chain_client(genesis_hash: &str, network: &Network) -> Result<Client> {
    for url in [&network.rpc_url, &network.indexer_url, &network.prover_url] {
        loopback_port(url)?;
    }
    let rpc = SolanaRpc::with_client(RpcClient::new_with_commitment(
        network.rpc_url.clone(),
        CommitmentConfig::finalized(),
    ));
    let genesis = rpc.client().get_genesis_hash()?.to_string();
    assert_eq!(genesis, genesis_hash);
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

fn assets(asset_file: &Path) -> Result<[Asset; 4]> {
    let mints: TokenMints = read_json(asset_file)?;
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

fn funding_notes(wallet: &AnonymousWallet) -> impl Iterator<Item = &WalletUtxo> {
    wallet
        .notes()
        .iter()
        .filter(|note| wallet.note_state(note) == NoteState::Spendable)
}

fn note_for(wallet: &AnonymousWallet, mint: Address, amount: u64) -> Result<&WalletUtxo> {
    note_in_state(wallet, mint, amount, NoteState::Spendable)
}

fn note_in_state(
    wallet: &AnonymousWallet,
    mint: Address,
    amount: u64,
    state: NoteState,
) -> Result<&WalletUtxo> {
    let mut matching = wallet.notes().iter().filter(|note| {
        note.utxo.amount == amount
            && note.utxo.asset.asset == mint
            && wallet.note_state(note) == state
    });
    let note = matching.next().ok_or("expected note missing")?;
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
    origin_rpc: AsyncRpcClient,
    ring: CustomRing,
    tree: Address,
    owner: ShieldedKeypair,
    keys: RotatingRingKeys,
    payer: ShieldedKeypair,
}

impl TestClient {
    fn new(fixture: &Fixture, network: &Network, payer_file: &Path) -> Result<Self> {
        Self::for_wallet(
            &fixture.genesis_hash,
            network,
            CustomRing::new(fixture.ring_program.parse()?),
            fixture.tree.parse()?,
            &fixture.owner_file,
            payer_file,
        )
    }

    fn for_wallet(
        genesis_hash: &str,
        network: &Network,
        ring: CustomRing,
        tree: Address,
        owner_file: &Path,
        payer_file: &Path,
    ) -> Result<Self> {
        let owner = keypair(owner_file)?;
        let payer = keypair(payer_file)?;
        assert_ne!(owner.pubkey(), payer.pubkey());
        let keys = RotatingRingKeys::new(&owner)?;
        assert_eq!(tree, pda::tree(0));
        Ok(Self {
            client: chain_client(genesis_hash, network)?,
            runtime: BlockingRuntime::new(),
            origin_rpc: AsyncRpcClient::new_with_commitment(
                network.rpc_url.clone(),
                CommitmentConfig::finalized(),
            ),
            ring,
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
        let chain = self.client.zolana();
        let rpc = chain.rpc().inner();
        let assets = RingAssets::new(fetch_spl_asset_registrations(rpc, None)?)?;
        let history = ViewingHistory::new(self.keys.identity_viewing_pubkey(), 0);
        let mut tags = AnonymousWallet::new(history.clone());
        let mut full = AnonymousWallet::new(history.with_ring(self.ring.program_id(), None));
        let origin = FinalizedRpcOrigin::new(&self.origin_rpc);
        let sources = RingWalletSources {
            indexer: chain.indexer(),
            origin: &origin,
        };
        let config = IndexerRpcConfig::at_slot(rpc.get_slot()?);
        self.runtime.block_on(async {
            loop {
                let full_scan = AnonymousSync::new(&self.keys, &assets)
                    .with_indexer_config(config)
                    .fetch_wallet_with_sources(&sources, &full)
                    .await?;
                full.absorb(full_scan)?;
                if full.recovery_status() == RecoveryStatus::Complete {
                    break;
                }
            }
            let tag_scan = RingConfidentialScan::new(&self.keys, &assets)
                .with_indexer_config(config)
                .sync(&sources, &tags, &[])
                .await?;
            tags.absorb(tag_scan)?;
            let funding = |wallet: &AnonymousWallet| {
                funding_notes(wallet)
                    .filter(|note| note.utxo.amount != 0)
                    .map(|note| (note.utxo_hash, note.utxo.amount))
                    .collect::<BTreeMap<_, _>>()
            };
            assert_eq!(funding(&tags), funding(&full));
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(full)
    }

    fn issue(&self, asset: Asset, amount: u64, request_index: u64) -> Result<DepositReceipt> {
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
        let request_tag = ViewingHistory::new(self.keys.identity_viewing_pubkey(), 0)
            .with_request_count(request_index)
            .request_tag(&self.keys)?
            .tag;
        let prepare_started = Instant::now();
        let descriptor = self.runtime.block_on(prepare_actual_output_descriptor(
            &self.client,
            ActualOutputDescriptorParams {
                ring: self.ring,
                recipient: &recipient,
                request_tag,
                output_tree: self.tree,
                asset: deposit_asset,
                authority: execution.pubkey(),
                reservation_payer: payer.pubkey(),
                minimum_output: amount,
                keep_lamports,
                expiry_unix_ts: u32::MAX,
            },
        ))?;
        let prepare_elapsed_ms = prepare_started.elapsed().as_millis();
        assert_eq!(asset.balance(rpc, source)?, source_before);
        assert_eq!(asset.balance(rpc, vault)?, vault_before);
        let settlement = |minimum_output| -> Result<Instruction> {
            let mut instruction =
                build_settle_actual_output_instruction(ActualOutputSettlementParams {
                    descriptor: &descriptor,
                    authority: execution.pubkey(),
                    reservation_payer: payer.pubkey(),
                    asset: deposit_asset,
                    minimum_output: amount,
                    keep_lamports,
                    expiry_unix_ts: u32::MAX,
                })?;
            if minimum_output != amount {
                // A changed settlement request must be rejected by the certified intent.
                let mut request = ActualOutputIxData::parse(&instruction.data[1..])?;
                request.minimum_output = minimum_output;
                instruction.data.truncate(1);
                instruction.data.extend(wincode::serialize(&request)?);
            }
            Ok(instruction)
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
        let accounts = [&funding, &correct]
            .into_iter()
            .flat_map(|ix| {
                std::iter::once(ix.program_id).chain(ix.accounts.iter().map(|meta| meta.pubkey))
            })
            .chain(std::iter::once(payer.pubkey()))
            .collect::<BTreeSet<_>>()
            .len();
        let signature = land(
            rpc,
            payer,
            &[funding.clone(), correct],
            &[payer, &execution],
            1_400_000,
        )?;
        let slot = signature_slot(rpc, &signature)?;
        let confirmed = rpc.client().get_transaction_with_config(
            &signature,
            RpcTransactionConfig {
                encoding: Some(UiTransactionEncoding::Base64),
                ..FINALIZED_ORIGIN_TRANSACTION_CONFIG
            },
        )?;
        let EncodedTransaction::Binary(wire, _) = confirmed.transaction.transaction else {
            return Err("settled transaction has no canonical wire bytes".into());
        };
        let serialized_bytes = STANDARD.decode(wire)?.len();
        let meta = confirmed
            .transaction
            .meta
            .ok_or("settled transaction has no metadata")?;
        let compute_units = Option::<u64>::from(meta.compute_units_consumed)
            .ok_or("settled transaction has no compute metrics")?;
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
            &[funding, settlement(amount)?],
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
            prepare_elapsed_ms,
            serialized_bytes,
            accounts,
            proof_count: 2,
            compute_units,
            network_fee_lamports: meta.fee,
            reservation_lamports: reservation_account.lamports,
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
    assert!(funding_notes(&issuer.scan()?).all(|note| note.utxo.amount == 0));
    let mut deposits = Vec::new();
    for (request_index, (asset, amount)) in (0..).zip(
        assets(&fixture.asset_file)?
            .into_iter()
            .zip([2_000_000, 2_300, 2_600, 2_900]),
    ) {
        let deposit = issuer.issue(asset, amount, request_index)?;
        println!("{}", serde_json::to_string(&deposit)?);
        deposits.push(deposit);
    }
    if fixture.mixed_sol {
        let deposit = issuer.issue(assets(&fixture.asset_file)?[0], 2_200_000, 4)?;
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
#[ignore = "requires native_issue, holder enrollment before blackout, and independent replay"]
fn native_recover_and_exit() -> Result<()> {
    let fixture = fixture()?;
    assert!(fixture.mixed_sol);
    let network: Network = read_json(&fixture.independent_network_file)?;
    check_blackout(&fixture.primary, &network, &fixture.closed_services)?;
    let recovery = TestClient::new(&fixture, &network, &fixture.exit_payer_file)?;
    let evidence: IssuanceEvidence = read_json(&fixture.issue_evidence_file)?;
    assert_eq!(evidence.genesis_hash, fixture.genesis_hash);
    assert_eq!(evidence.ring_program, fixture.ring_program);
    assert_eq!(evidence.holder, recovery.owner.pubkey().to_string());
    assert_ne!(evidence.payer, recovery.payer.pubkey().to_string());
    let cold = recovery.scan()?;
    assert_eq!(
        funding_notes(&cold).filter(|n| n.utxo.amount > 0).count(),
        evidence.deposits.len()
    );
    for deposit in &evidence.deposits {
        let note = note_for(&cold, deposit.mint.parse()?, deposit.amount.parse()?)?;
        check_measured_note(note, &recovery.owner)?;
        assert_eq!(hex::encode(note.utxo_hash), deposit.measured_commitment);
        assert_eq!(hex::encode(note.nullifier), deposit.spend_nullifier);
    }
    let assets = assets(&fixture.asset_file)?;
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
    assert!(funding_notes(&recovery.scan()?).all(|note| note.utxo.amount == 0));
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

fn check_blackout(primary: &Network, network: &Network, closed_services: &[String]) -> Result<()> {
    assert_eq!(network.rpc_url, primary.rpc_url);
    assert_ne!(network.indexer_url, primary.indexer_url);
    assert_ne!(network.prover_url, primary.prover_url);
    for service in closed_services {
        let port = loopback_port(service)?;
        let origin: SocketAddr = ([127, 0, 0, 1], port).into();
        assert!(TcpStream::connect_timeout(&origin, Duration::from_secs(2)).is_err());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypeScriptFixture {
    genesis_hash: String,
    ring_program: String,
    tree: String,
    #[serde(flatten)]
    primary: Network,
    closed_services: Vec<String>,
    asset_file: PathBuf,
    rust_owner_file: PathBuf,
    payer_file: PathBuf,
    exit_payer_file: Option<PathBuf>,
    independent_network_file: PathBuf,
}

#[test]
#[ignore = "requires the TypeScript issuance fixture and independently replayed Localnet services"]
fn recover_typescript_issuance() -> Result<()> {
    let fixture: TypeScriptFixture = read_json(Path::new(&env::var("RING_MEASURED_CONTEXT")?))?;
    let network: Network = read_json(&fixture.independent_network_file)?;
    check_blackout(&fixture.primary, &network, &fixture.closed_services)?;
    let recovery = TestClient::for_wallet(
        &fixture.genesis_hash,
        &network,
        CustomRing::new(fixture.ring_program.parse()?),
        fixture.tree.parse()?,
        &fixture.rust_owner_file,
        fixture
            .exit_payer_file
            .as_ref()
            .unwrap_or(&fixture.payer_file),
    )?;
    let mut exits = Vec::new();
    for (asset, amount) in assets(&fixture.asset_file)?
        .into_iter()
        .zip([4_100_000, 2_300, 2_600, 2_900])
    {
        let wallet = recovery.scan()?;
        let note = note_for(&wallet, asset.mint, amount)?;
        check_measured_note(note, &recovery.owner)?;
        exits.push(recovery.exit(asset, note, amount)?);
        let cold = recovery.scan()?;
        assert!(!funding_notes(&cold).any(|other| other.utxo_hash == note.utxo_hash));
        assert_eq!(
            cold.balances()
                .get(&asset.mint)
                .map_or(0, |balance| balance.spendable),
            0
        );
        let zero = note_in_state(&cold, SOL_MINT, 2_432_198, NoteState::ExposedIfSpent)?;
        assert_eq!(zero.nullifier_pubkey, ZERO_NULLIFIER_PUBKEY);
        assert_eq!(
            cold.balances()[&SOL_MINT].exposed_if_spent,
            zero.utxo.amount
        );
    }
    println!("{}", serde_json::to_string(&exits)?);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PdaCpiFixture {
    genesis_hash: String,
    ring_program: String,
    tree: String,
    #[serde(flatten)]
    network: Network,
    owner_file: PathBuf,
    sponsor_file: PathBuf,
    app_program: String,
    evidence_file: PathBuf,
    asset_file: Option<PathBuf>,
}

/// Positive local qualification of a generic test PDA as the settlement authority.
/// The test-only forwarder promotes the PDA to a signer solely in the Ring
/// authority slot. A separate sponsor funds the source and address reservation.
#[test]
#[ignore = "requires isolated Localnet, genuine stock keys and the generic measured PDA forwarder SBF"]
fn measured_pda_cpi_issue_sol() -> Result<()> {
    let context: PdaCpiFixture = read_json(Path::new(&env::var("RING_MEASURED_PDA_CONTEXT")?))?;
    let ring = CustomRing::new(context.ring_program.parse()?);
    let tree: Address = context.tree.parse()?;
    let test = TestClient::for_wallet(
        &context.genesis_hash,
        &context.network,
        ring,
        tree,
        &context.owner_file,
        &context.sponsor_file,
    )?;
    let sponsor = &test.payer;
    let app: Address = context.app_program.parse()?;
    let authority = Address::find_program_address(&[b"measured_settlement_authority"], &app).0;
    assert_ne!(authority, sponsor.pubkey());
    let rpc = test.rpc();
    let amount = 2_000_000;
    let minimum = 1_000_000;
    let keep_lamports = 1_000_000;
    assert!(rpc.get_balance(sponsor.pubkey())? >= amount + keep_lamports + 100_000_000);
    let vault = Address::new_from_array(SOL_INTERFACE);
    let before_vault = rpc.get_balance(vault)?;
    let before_authority = rpc.get_balance(authority)?;
    assert_eq!(before_authority, 0);
    let recipient = RingAddress {
        recipient: test.owner.shielded_address()?,
        ring_program_id: ring.program_id(),
        list_salt: test.owner.list_salt(&ring.program_id())?,
    };
    let request_tag = ViewingHistory::new(test.keys.identity_viewing_pubkey(), 0)
        .with_request_count(0)
        .request_tag(&test.keys)?
        .tag;
    let prepared_at = Instant::now();
    let descriptor = test.runtime.block_on(prepare_actual_output_descriptor(
        &test.client,
        ActualOutputDescriptorParams {
            ring,
            recipient: &recipient,
            request_tag,
            output_tree: tree,
            asset: DepositAsset::Sol,
            authority,
            reservation_payer: sponsor.pubkey(),
            minimum_output: minimum,
            keep_lamports,
            expiry_unix_ts: u32::MAX,
        },
    ))?;
    let prepare_ms = prepared_at.elapsed().as_millis();
    assert_eq!(rpc.get_balance(vault)?, before_vault);
    assert_eq!(rpc.get_balance(authority)?, before_authority);
    let direct = build_settle_actual_output_instruction(ActualOutputSettlementParams {
        descriptor: &descriptor,
        authority,
        reservation_payer: sponsor.pubkey(),
        asset: DepositAsset::Sol,
        minimum_output: minimum,
        keep_lamports,
        expiry_unix_ts: u32::MAX,
    })?;
    let authority_index = direct
        .accounts
        .iter()
        .position(|meta| meta.pubkey == authority)
        .ok_or("settlement authority absent")?;
    let sponsor_index = direct
        .accounts
        .iter()
        .position(|meta| meta.pubkey == sponsor.pubkey())
        .ok_or("reservation sponsor absent")?;
    assert!(direct.accounts[authority_index].is_signer);
    assert!(direct.accounts[sponsor_index].is_signer);
    assert_eq!(authority_index - sponsor_index, 6);
    let mut forwarded = direct.accounts;
    forwarded[authority_index].is_signer = false;
    let mut outer_accounts = vec![
        AccountMeta::new_readonly(sponsor.pubkey(), true),
        AccountMeta::new(authority, false),
        AccountMeta::new_readonly(ring.program_id(), false),
    ];
    outer_accounts.append(&mut forwarded);
    let via_app = Instruction {
        program_id: app,
        accounts: outer_accounts,
        data: direct.data,
    };
    let funding = solana_system_interface::instruction::transfer(
        &sponsor.pubkey(),
        &authority,
        amount + keep_lamports,
    );
    assert!(via_app
        .accounts
        .iter()
        .all(|meta| meta.pubkey != test.owner.pubkey()));
    let signature = land(rpc, sponsor, &[funding, via_app], &[sponsor], 1_400_000)?;
    let slot = signature_slot(rpc, &signature)?;
    let confirmed = rpc.client().get_transaction_with_config(
        &signature,
        RpcTransactionConfig {
            encoding: Some(UiTransactionEncoding::Base64),
            ..FINALIZED_ORIGIN_TRANSACTION_CONFIG
        },
    )?;
    let EncodedTransaction::Binary(wire, _) = confirmed.transaction.transaction else {
        return Err("settled transaction has no canonical wire".into());
    };
    let serialized_bytes = STANDARD.decode(wire)?.len();
    let meta = confirmed
        .transaction
        .meta
        .ok_or("settled transaction has no metadata")?;
    let compute_units = Option::<u64>::from(meta.compute_units_consumed)
        .ok_or("settled transaction has no compute metric")?;
    let logs = Option::<Vec<String>>::from(meta.log_messages)
        .ok_or("settled transaction has no invocation logs")?;
    assert!(logs
        .iter()
        .any(|line| line.contains(&format!("Program {} invoke [2]", ring.program_id()))));
    assert!(logs
        .iter()
        .any(|line| line.contains(&format!("Program {} invoke [3]", PROGRAM_ID_PUBKEY))));
    assert_eq!(rpc.get_balance(authority)?, keep_lamports);
    assert_eq!(rpc.get_balance(vault)? - before_vault, amount);
    let wallet = test.scan()?;
    let note = note_for(&wallet, SOL_MINT, amount)?;
    check_measured_note(note, &test.owner)?;
    let receipt = serde_json::json!({
        "genesisHash": context.genesis_hash,
        "ringProgram": context.ring_program,
        "appProgram": context.app_program,
        "settlementAuthorityPda": authority.to_string(),
        "reservationSponsor": sponsor.pubkey().to_string(),
        "protectedRecipientWallet": test.owner.pubkey().to_string(),
        "signature": signature.to_string(),
        "slot": slot.to_string(),
        "amount": amount.to_string(),
        "minimum": minimum.to_string(),
        "authorityRetainedLamports": keep_lamports.to_string(),
        "vaultBefore": before_vault.to_string(),
        "vaultAfter": rpc.get_balance(vault)?.to_string(),
        "measuredCommitment": hex::encode(note.utxo_hash),
        "spendNullifier": hex::encode(note.nullifier),
        "prepareMs": prepare_ms,
        "serializedBytes": serialized_bytes,
        "computeUnits": compute_units.to_string(),
        "networkFeeLamports": meta.fee.to_string(),
        "ringCpiDepth": 2,
        "sppCpiDepth": 3,
    });
    fs::write(&context.evidence_file, serde_json::to_vec_pretty(&receipt)?)?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}

/// Exercise the same application PDA with classic SPL and the supported Token-2022
/// configurations. The certificate binds a lower minimum; the Ring measures the
/// amount that the preceding token transfer actually leaves in the PDA's ATA.
#[test]
#[ignore = "requires isolated Localnet, test token mints, genuine stock keys and the generic measured PDA forwarder SBF"]
fn measured_pda_cpi_issue_tokens() -> Result<()> {
    let context: PdaCpiFixture = read_json(Path::new(&env::var("RING_MEASURED_PDA_CONTEXT")?))?;
    let asset_file = context
        .asset_file
        .as_ref()
        .ok_or("missing PDA token assets")?;
    let ring = CustomRing::new(context.ring_program.parse()?);
    let tree: Address = context.tree.parse()?;
    let test = TestClient::for_wallet(
        &context.genesis_hash,
        &context.network,
        ring,
        tree,
        &context.owner_file,
        &context.sponsor_file,
    )?;
    let sponsor = &test.payer;
    let app: Address = context.app_program.parse()?;
    let authority = Address::find_program_address(&[b"measured_settlement_authority"], &app).0;
    assert_ne!(authority, sponsor.pubkey());
    let rpc = test.rpc();
    let recipient = RingAddress {
        recipient: test.owner.shielded_address()?,
        ring_program_id: ring.program_id(),
        list_salt: test.owner.list_salt(&ring.program_id())?,
    };
    let mut results = Vec::new();
    for (index, (asset, amount)) in assets(asset_file)?[1..]
        .iter()
        .copied()
        .zip([2_300_u64, 2_600, 2_900])
        .enumerate()
    {
        let token_program = asset.token_program.ok_or("expected SPL asset")?;
        let source = asset
            .ata(sponsor.pubkey(), authority)
            .ok_or("missing PDA token account")?;
        let inventory = asset
            .ata(sponsor.pubkey(), sponsor.pubkey())
            .ok_or("missing sponsor inventory")?;
        let vault = asset.vault();
        let mut setup = Vec::new();
        if rpc
            .client()
            .get_account_with_commitment(&vault, CommitmentConfig::finalized())?
            .value
            .is_none()
        {
            setup.push(
                CreateSplInterface {
                    authority: sponsor.pubkey(),
                    mint: asset.mint,
                    token_program,
                }
                .instruction(),
            );
        }
        setup.push(source.instruction());
        finalized(rpc, &land(rpc, sponsor, &setup, &[sponsor], 300_000)?)??;
        assert_eq!(asset.balance(rpc, source.address())?, 0);
        let before_vault = asset.balance(rpc, vault)?;
        let request_tag = ViewingHistory::new(test.keys.identity_viewing_pubkey(), 0)
            .with_request_count(index as u64)
            .request_tag(&test.keys)?
            .tag;
        let minimum = amount / 2;
        let descriptor = test.runtime.block_on(prepare_actual_output_descriptor(
            &test.client,
            ActualOutputDescriptorParams {
                ring,
                recipient: &recipient,
                request_tag,
                output_tree: tree,
                asset: DepositAsset::Spl(DepositSplAccounts {
                    mint: asset.mint,
                    user_token: source.address(),
                    token_program,
                }),
                authority,
                reservation_payer: sponsor.pubkey(),
                minimum_output: minimum,
                keep_lamports: 0,
                expiry_unix_ts: u32::MAX,
            },
        ))?;
        let direct = build_settle_actual_output_instruction(ActualOutputSettlementParams {
            descriptor: &descriptor,
            authority,
            reservation_payer: sponsor.pubkey(),
            asset: DepositAsset::Spl(DepositSplAccounts {
                mint: asset.mint,
                user_token: source.address(),
                token_program,
            }),
            minimum_output: minimum,
            keep_lamports: 0,
            expiry_unix_ts: u32::MAX,
        })?;
        let authority_index = direct
            .accounts
            .iter()
            .position(|meta| meta.pubkey == authority)
            .ok_or("PDA authority absent")?;
        let sponsor_index = direct
            .accounts
            .iter()
            .position(|meta| meta.pubkey == sponsor.pubkey())
            .ok_or("sponsor absent")?;
        assert_eq!(authority_index - sponsor_index, 6);
        assert!(direct.accounts[authority_index].is_signer);
        assert!(direct.accounts[sponsor_index].is_signer);
        let mut forwarded = direct.accounts;
        forwarded[authority_index].is_signer = false;
        let mut outer_accounts = vec![
            AccountMeta::new_readonly(sponsor.pubkey(), true),
            AccountMeta::new(authority, false),
            AccountMeta::new_readonly(ring.program_id(), false),
        ];
        outer_accounts.append(&mut forwarded);
        let via_app = Instruction {
            program_id: app,
            accounts: outer_accounts,
            data: direct.data,
        };
        let funding = spl_token_2022_interface::instruction::transfer_checked(
            &token_program,
            &inventory.address(),
            &asset.mint,
            &source.address(),
            &sponsor.pubkey(),
            &[],
            amount,
            0,
        )?;
        assert!(via_app
            .accounts
            .iter()
            .all(|meta| meta.pubkey != test.owner.pubkey()));
        let signature = land(rpc, sponsor, &[funding, via_app], &[sponsor], 1_400_000)?;
        let slot = signature_slot(rpc, &signature)?;
        assert_eq!(asset.balance(rpc, source.address())?, 0);
        assert_eq!(asset.balance(rpc, vault)? - before_vault, amount);
        let wallet = test.scan()?;
        let note = note_for(&wallet, asset.mint, amount)?;
        check_measured_note(note, &test.owner)?;
        results.push(serde_json::json!({
            "asset": asset.name,
            "mint": asset.mint.to_string(),
            "amount": amount.to_string(),
            "minimum": minimum.to_string(),
            "signature": signature.to_string(),
            "slot": slot.to_string(),
            "source": source.address().to_string(),
            "authority": authority.to_string(),
            "sponsor": sponsor.pubkey().to_string(),
            "measuredCommitment": hex::encode(note.utxo_hash),
        }));
    }
    fs::write(&context.evidence_file, serde_json::to_vec_pretty(&results)?)?;
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalV5Fixture {
    genesis_hash: String,
    ring_program: String,
    tree: String,
    #[serde(flatten)]
    network: Network,
    owner_file: PathBuf,
    payer_file: PathBuf,
    settlement_signature: String,
    evidence_file: PathBuf,
    mint: Option<String>,
    amount: Option<u64>,
    token_program: Option<String>,
}

/// Recover a genuinely finalized format-5 settlement issued by the pinned
/// historical program and withdraw it with the current client and original keys.
#[test]
#[ignore = "requires an isolated historical format-5 Localnet and its finalized issuance"]
fn historical_v5_live_recover_and_exit() -> Result<()> {
    let context: HistoricalV5Fixture =
        read_json(Path::new(&env::var("RING_MEASURED_V5_CONTEXT")?))?;
    let ring_program: Address = context.ring_program.parse()?;
    let test = TestClient::for_wallet(
        &context.genesis_hash,
        &context.network,
        CustomRing::new(ring_program),
        context.tree.parse()?,
        &context.owner_file,
        &context.payer_file,
    )?;
    let signature: Signature = context.settlement_signature.parse()?;
    let transaction = test.rpc().client().get_transaction_with_config(
        &signature,
        RpcTransactionConfig {
            encoding: Some(UiTransactionEncoding::Json),
            ..FINALIZED_ORIGIN_TRANSACTION_CONFIG
        },
    )?;
    let EncodedTransaction::Json(raw) = transaction.transaction.transaction else {
        return Err("historical settlement has no finalized JSON transaction".into());
    };
    let message = serde_json::to_value(&raw.message)?;
    let keys = message["accountKeys"]
        .as_array()
        .ok_or("historical transaction has no account keys")?;
    let instructions = message["instructions"]
        .as_array()
        .ok_or("historical transaction has no instructions")?;
    let mut authentic_v5 = false;
    for instruction in instructions {
        let index = instruction["programIdIndex"]
            .as_u64()
            .ok_or("historical instruction lacks program index")? as usize;
        if keys.get(index).and_then(serde_json::Value::as_str)
            != Some(context.ring_program.as_str())
        {
            continue;
        }
        let data = instruction["data"]
            .as_str()
            .ok_or("historical Ring instruction lacks data")?;
        let wire = bs58::decode(data).into_vec()?;
        authentic_v5 |= wire.get(1) == Some(&5);
    }
    assert!(
        authentic_v5,
        "the finalized Ring settlement was not format 5"
    );
    eprintln!("historical format 5 wire confirmed");
    let wallet = test.scan()?;
    eprintln!("historical note scan completed");
    let mint: Address = context
        .mint
        .as_deref()
        .map(str::parse)
        .transpose()?
        .unwrap_or(SOL_MINT);
    let amount = context.amount.unwrap_or(2_000_000);
    let token_program = match context.token_program.as_deref() {
        Some(program) => Some(program.parse()?),
        None if mint == SOL_MINT => None,
        None => return Err("historical token fixture requires tokenProgram".into()),
    };
    let note = note_for(&wallet, mint, amount)?;
    check_measured_note(note, &test.owner)?;
    let commitment = hex::encode(note.utxo_hash);
    let exit = test.exit(
        Asset {
            name: "historical asset",
            mint,
            token_program,
        },
        note,
        amount,
    )?;
    let cold = test.scan()?;
    assert!(!funding_notes(&cold).any(|other| other.utxo_hash == note.utxo_hash));
    let receipt = serde_json::json!({
        "genesisHash": context.genesis_hash,
        "ringProgram": context.ring_program,
        "historicalSettlementSignature": context.settlement_signature,
        "historicalFormat": 5,
        "mint": mint.to_string(),
        "amount": amount.to_string(),
        "measuredCommitment": commitment,
        "withdrawal": exit,
    });
    fs::write(&context.evidence_file, serde_json::to_vec_pretty(&receipt)?)?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}
