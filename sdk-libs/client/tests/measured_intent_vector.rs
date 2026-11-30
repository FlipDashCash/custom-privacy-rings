use custom_ring_interface::actual_output::{ActualOutputIntent, SETTLEMENT_INTENT_BYTES};
use serde_json::Value;
use spr_transaction::instructions::transact::PrivateTxHash;

fn field(value: &Value, name: &str) -> [u8; 32] {
    hex::decode(value[name].as_str().expect("hex field"))
        .expect("valid hex")
        .try_into()
        .expect("32-byte field")
}

#[test]
fn measured_intent_v6_matches_shared_wire_and_private_transaction_vectors() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test-vectors/actual-output-intent-v6.json"
    ))
    .unwrap();
    let intent = ActualOutputIntent {
        ring_program_id: field(&fixture, "ring_program_id"),
        authority: field(&fixture, "authority"),
        source: field(&fixture, "source"),
        asset_kind: u8::try_from(fixture["asset_kind"].as_u64().unwrap()).unwrap(),
        mint: field(&fixture, "mint"),
        token_program: field(&fixture, "token_program"),
        output_tree: field(&fixture, "output_tree"),
        reservation_payer: field(&fixture, "reservation_payer"),
        minimum_output: fixture["minimum_output"].as_str().unwrap().parse().unwrap(),
        keep_lamports: fixture["keep_lamports"].as_str().unwrap().parse().unwrap(),
        expiry_unix_ts: u32::try_from(fixture["expiry_unix_ts"].as_u64().unwrap()).unwrap(),
    };
    let wire = intent.encode();
    assert_eq!(wire.len(), SETTLEMENT_INTENT_BYTES);
    assert_eq!(hex::encode(wire), fixture["preimage_hex"].as_str().unwrap());
    let intent_hash = intent.hash().unwrap();
    assert_eq!(
        hex::encode(intent_hash),
        fixture["intent_hash_hex"].as_str().unwrap()
    );
    let private = &fixture["private_tx_hash_fixture"];
    let input_hashes: Vec<[u8; 32]> = private["input_hashes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            hex::decode(item.as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        })
        .collect();
    let output_hashes: Vec<[u8; 32]> = private["output_hashes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            hex::decode(item.as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        })
        .collect();
    let address_nullifiers: Vec<[u8; 32]> = private["address_nullifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            hex::decode(item.as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        })
        .collect();
    assert_eq!(address_nullifiers, vec![intent_hash]);
    let blinding = field(private, "private_tx_blinding");
    let hash = PrivateTxHash {
        input_hashes: &input_hashes,
        output_hashes: &output_hashes,
        address_nullifiers: Some(&address_nullifiers),
        blinding: &blinding,
    }
    .hash()
    .unwrap();
    assert_eq!(
        hex::encode(hash),
        private["private_tx_hash_hex"].as_str().unwrap()
    );
}
