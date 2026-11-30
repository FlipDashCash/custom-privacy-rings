//! Test-only PDA signer for generic measured Ring settlement CPI.
//! This fixture holds no user authorization or venue logic.
use arrayvec::ArrayVec;
use custom_ring_interface::{actual_output::ActualOutputIxData, tag};
use pinocchio::{
    cpi::{invoke_signed_with_bounds, Seed, Signer},
    error::ProgramError,
    instruction::{InstructionAccount, InstructionView},
    AccountView, Address, ProgramResult,
};
use spr_interface::instruction::DepositAssetKind;

pinocchio::entrypoint!(process_instruction);
const AUTHORITY_SEED: &[u8] = b"measured_settlement_authority";
const MAX_ACCOUNTS: usize = 16;

pub fn process_instruction(
    program_id: &Address,
    accounts: &mut [AccountView],
    data: &[u8],
) -> ProgramResult {
    let [sponsor, authority, ring_program, settlement @ ..] = &*accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !sponsor.is_signer()
        || !ring_program.executable()
        || data.first() != Some(&tag::SETTLE_ACTUAL_OUTPUT)
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    let (expected, bump) = Address::derive_program_address(&[AUTHORITY_SEED], program_id)
        .ok_or(ProgramError::InvalidSeeds)?;
    if authority.address() != &expected || sponsor.address() == &expected {
        return Err(ProgramError::InvalidArgument);
    }
    let request =
        ActualOutputIxData::parse(&data[1..]).map_err(|_| ProgramError::InvalidInstructionData)?;
    let asset_accounts = match request.asset {
        DepositAssetKind::Sol => 2,
        DepositAssetKind::Spl { .. } => 4,
    };
    if !((11 + asset_accounts)..=(12 + asset_accounts)).contains(&settlement.len()) {
        return Err(ProgramError::InvalidInstructionData);
    }
    let authority_index = settlement.len() - 3 - asset_accounts;
    let sponsor_index = authority_index - 6;
    if settlement[authority_index].address() != &expected
        || settlement[sponsor_index].address() != sponsor.address()
        || !settlement[sponsor_index].is_signer()
        || settlement
            .iter()
            .enumerate()
            .any(|(i, account)| i != authority_index && account.address() == &expected)
    {
        return Err(ProgramError::InvalidArgument);
    }
    let mut metas = ArrayVec::<InstructionAccount, MAX_ACCOUNTS>::new();
    for (index, account) in settlement.iter().enumerate() {
        metas
            .try_push(InstructionAccount::new(
                account.address(),
                account.is_writable(),
                account.is_signer() || index == authority_index,
            ))
            .map_err(|_| ProgramError::NotEnoughAccountKeys)?;
    }
    let instruction = InstructionView {
        program_id: ring_program.address(),
        accounts: &metas,
        data,
    };
    let bump_seed = [bump];
    let seeds = [Seed::from(AUTHORITY_SEED), Seed::from(&bump_seed)];
    invoke_signed_with_bounds::<MAX_ACCOUNTS, _>(
        &instruction,
        settlement,
        &[Signer::from(seeds.as_slice())],
    )
}
