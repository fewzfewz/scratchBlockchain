//! Issuance and its distribution to stakers.
//!
//! **Inflation follows the bonded ratio** (as in the Cosmos SDK `x/mint`):
//! the annual rate moves toward `INFLATION_MAX` while less than
//! `GOAL_BONDED` of the supply is staked and toward `INFLATION_MIN` while
//! more is, by at most `INFLATION_RATE_CHANGE` per year, adjusted every
//! block:
//!
//! ```text
//! inflation += (1 - bonded_ratio / GOAL_BONDED) * INFLATION_RATE_CHANGE / BLOCKS_PER_YEAR
//! provision  = supply * inflation / BLOCKS_PER_YEAR
//! ```
//!
//! **Supply** is `genesis + issued - burned + bridge minted - slashed`:
//! genesis balances and stakes, plus every block's provision, minus burned
//! base fees (net of the treasury's share), plus tokens bridged in and not
//! yet bridged out, minus stake burned by slashing. Those are the only ways
//! tokens are created or destroyed.
//!
//! **Distribution.** Each block's provision is split across the set that
//! certified it, by stake. From a validator's share, its commission and the
//! part earned by its own stake go to its reward account at once; the part
//! earned by delegations is added to the validator's `reward_index` (reward
//! per staked wei, scaled by 1e18). A delegation remembers the index when it
//! was made or last settled, and is owed `amount * (index - its index)`.
//! It is paid on `claim_rewards`, on `undelegate` and on adding to the
//! delegation, so a block costs O(validators), not O(delegations).
//!
//! All arithmetic is integer (fixed point, 1e18 = 1.0), so every node
//! computes the same provision.

use std::sync::Arc;

use revm::primitives::U256;
use serde::{Deserialize, Serialize};
use storage::trie::PatriciaTrie;
use storage::ChainStore;
use tokio::sync::Mutex;

use common::consensus_types::ValidatorInfo;

use crate::governance_store::{load_validators, persist_validators, ValidatorEntry};

/// Fixed-point 1.0.
pub const DEC: u128 = 1_000_000_000_000_000_000;
/// Blocks in a year at the 3 s target block time.
pub const BLOCKS_PER_YEAR: u128 = 10_512_000;
/// Lowest annual inflation (7%).
pub const INFLATION_MIN: u128 = DEC * 7 / 100;
/// Highest annual inflation (20%).
pub const INFLATION_MAX: u128 = DEC * 20 / 100;
/// Most inflation can move in a year (13 percentage points).
pub const INFLATION_RATE_CHANGE: u128 = DEC * 13 / 100;
/// Staked share of the supply that inflation aims for (67%).
pub const GOAL_BONDED: u128 = DEC * 67 / 100;
/// Inflation at genesis (13%).
pub const INFLATION_INITIAL: u128 = DEC * 13 / 100;

const STATE_KEY: &[u8] = b"economics/state";

/// Issuance state, in the state trie. Amounts are decimal strings (wei).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EconomicsState {
    /// Genesis balances plus genesis stakes.
    pub genesis_supply: String,
    /// Total provisions paid since genesis.
    pub issued: String,
    /// Total base fees burned (net of the treasury's share).
    pub burned: String,
    /// Current annual inflation, fixed point (1e18 = 100%).
    pub inflation: String,
}

fn num(s: &str) -> u128 {
    s.parse().unwrap_or(0)
}

/// `a * b / c` without overflow (rounded down); 0 if `c` is 0.
pub fn mul_div(a: u128, b: u128, c: u128) -> u128 {
    if c == 0 {
        return 0;
    }
    let r = U256::from(a) * U256::from(b) / U256::from(c);
    r.try_into().unwrap_or(u128::MAX)
}

/// Seed the issuance state at genesis.
pub async fn init_genesis(
    trie: &Arc<Mutex<PatriciaTrie>>,
    genesis_supply: u128,
) -> Result<(), String> {
    let state = EconomicsState {
        genesis_supply: genesis_supply.to_string(),
        issued: "0".into(),
        burned: "0".into(),
        inflation: INFLATION_INITIAL.to_string(),
    };
    store(trie, &state).await
}

pub async fn load(trie: &Arc<Mutex<PatriciaTrie>>) -> Result<EconomicsState, String> {
    let guard = trie.lock().await;
    let bytes = guard
        .get(STATE_KEY)
        .map_err(|e| e.to_string())?
        .ok_or("no issuance state (chain created before STORAGE_FORMAT 5)")?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

async fn store(trie: &Arc<Mutex<PatriciaTrie>>, state: &EconomicsState) -> Result<(), String> {
    let bytes = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    trie.lock()
        .await
        .insert(STATE_KEY, &bytes)
        .map_err(|e| e.to_string())
}

/// Current total supply.
pub(crate) fn supply(
    state: &EconomicsState,
    chain_store: &ChainStore,
    validators: &[ValidatorEntry],
) -> u128 {
    let slashed: u128 = validators.iter().map(|v| num(&v.slashed)).sum();
    num(&state.genesis_supply)
        .saturating_add(num(&state.issued))
        .saturating_add(crate::bridge_mint::total_minted(chain_store))
        .saturating_sub(num(&state.burned))
        .saturating_sub(slashed)
}

/// Inflation after one block at `bonded / supply` staked.
pub fn next_inflation(inflation: u128, bonded: u128, supply: u128) -> u128 {
    let ratio = mul_div(bonded, DEC, supply).min(DEC);
    // (1 - ratio / goal), signed, fixed point.
    let gap = DEC as i128 - mul_div(ratio, DEC, GOAL_BONDED) as i128;
    let per_block = gap * INFLATION_RATE_CHANGE as i128 / DEC as i128 / BLOCKS_PER_YEAR as i128;
    let next = (inflation as i128 + per_block).max(0) as u128;
    next.clamp(INFLATION_MIN, INFLATION_MAX)
}

/// What one block paid.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockIssuance {
    /// The block's provision at the current inflation.
    pub provision: u128,
    /// What was actually credited (the provision less rounding).
    pub paid: u128,
    pub inflation: u128,
    pub supply: u128,
    pub bonded: u128,
}

fn own_stake(v: &ValidatorEntry) -> u128 {
    crate::governance_store::parse_stake_value(&v.stake)
}

/// Adjust inflation and pay this block's provision to `certifying` (the set
/// that certified the block, with its epoch stakes).
pub async fn distribute(
    trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    certifying: &[ValidatorInfo],
) -> Result<BlockIssuance, String> {
    let mut state = load(trie).await?;
    let mut validators = load_validators(trie).await?;
    let supply = supply(&state, chain_store, &validators);
    let bonded: u128 = certifying.iter().map(|v| v.stake).sum();
    let inflation = next_inflation(num(&state.inflation), bonded, supply);
    let provision = mul_div(supply, inflation, DEC) / BLOCKS_PER_YEAR;

    let mut paid = 0u128;
    for info in certifying {
        let share = mul_div(provision, info.stake, bonded);
        if share == 0 {
            continue;
        }
        let pk = hex::encode(&info.public_key);
        let operator = crate::accounts::address_of_public_key(&info.public_key);
        let Some(entry) = validators
            .iter_mut()
            .find(|v| v.public_key.eq_ignore_ascii_case(&pk))
        else {
            // Not in the registry any more: everything to its key's account.
            crate::accounts::credit(chain_store, &operator, share).map_err(|e| e.to_string())?;
            paid += share;
            continue;
        };
        let commission = share * u128::from(entry.commission_rate.min(100)) / 100;
        let rest = share - commission;
        let own = own_stake(entry);
        let delegated = num(&entry.total_delegated);
        let to_delegators = if delegated == 0 {
            0
        } else {
            mul_div(rest, delegated, own.saturating_add(delegated))
        };
        let index_step = mul_div(to_delegators, DEC, delegated);
        // What delegators can actually claim (the rest is rounding dust).
        let to_delegators = mul_div(index_step, delegated, DEC);
        entry.reward_index = num(&entry.reward_index)
            .saturating_add(index_step)
            .to_string();
        // Commission, the own-stake part and the rounding dust.
        let to_operator = share - to_delegators.min(rest);
        crate::accounts::credit(chain_store, &operator, to_operator).map_err(|e| e.to_string())?;
        paid += to_operator + to_delegators;
    }

    persist_validators(trie, &validators).await?;
    state.inflation = inflation.to_string();
    state.issued = num(&state.issued).saturating_add(paid).to_string();
    store(trie, &state).await?;
    Ok(BlockIssuance {
        provision,
        paid,
        inflation,
        supply,
        bonded,
    })
}

/// Record base fees burned (net of the treasury's share).
pub async fn record_burn(trie: &Arc<Mutex<PatriciaTrie>>, amount: u128) -> Result<(), String> {
    if amount == 0 {
        return Ok(());
    }
    let mut state = load(trie).await?;
    state.burned = num(&state.burned).saturating_add(amount).to_string();
    store(trie, &state).await
}

// ---------------------------------------------------------------------------
// Delegator rewards
// ---------------------------------------------------------------------------

fn delegation_key(delegator: &[u8; 20]) -> Vec<u8> {
    [
        b"delegations/".as_slice(),
        format!("0x{}", hex::encode(delegator)).as_bytes(),
    ]
    .concat()
}

/// Owed to one delegation entry at the validator's current `index`.
fn owed(entry: &serde_json::Value, index: u128) -> u128 {
    let amount = entry
        .get("amount")
        .and_then(|v| v.as_str())
        .map(num)
        .unwrap_or(0);
    let since = entry
        .get("reward_index")
        .and_then(|v| v.as_str())
        .map(num)
        .unwrap_or(index);
    mul_div(amount, index.saturating_sub(since), DEC)
}

fn validator_index(validators: &[ValidatorEntry], address: &str) -> u128 {
    validators
        .iter()
        .find(|v| v.address.eq_ignore_ascii_case(address))
        .map(|v| num(&v.reward_index))
        .unwrap_or(0)
}

/// Rewards owed to a delegator's entries (for all validators, or only
/// `only`); moves those entries' indexes to now. Nothing is written.
pub(crate) fn settle(
    list: &mut [serde_json::Value],
    validators: &[ValidatorEntry],
    only: Option<&str>,
) -> u128 {
    let mut total = 0u128;
    for entry in list.iter_mut() {
        let Some(val) = entry
            .get("validator_address")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            continue;
        };
        if only.is_some_and(|o| !o.eq_ignore_ascii_case(&val)) {
            continue;
        }
        let index = validator_index(validators, &val);
        total = total.saturating_add(owed(entry, index));
        entry["reward_index"] = serde_json::Value::String(index.to_string());
    }
    total
}

/// Pending (unclaimed) delegator rewards, for the RPC.
pub async fn pending_rewards(
    trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    delegator: &[u8; 20],
) -> Result<u128, String> {
    let validators = load_validators(trie).await?;
    let mut list = load_delegations(chain_store, delegator);
    Ok(settle(&mut list, &validators, None))
}

pub fn load_delegations(chain_store: &ChainStore, delegator: &[u8; 20]) -> Vec<serde_json::Value> {
    chain_store
        .get_state(&delegation_key(delegator))
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// `claim_rewards`: pay all of `delegator`'s pending rewards.
pub async fn claim(
    trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    delegator: &[u8; 20],
) -> Result<u128, String> {
    let validators = load_validators(trie).await?;
    let mut list = load_delegations(chain_store, delegator);
    if list.is_empty() {
        return Err("no delegations".into());
    }
    let amount = settle(&mut list, &validators, None);
    chain_store
        .put_state(
            &delegation_key(delegator),
            &serde_json::to_vec(&list).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    crate::accounts::credit(chain_store, delegator, amount).map_err(|e| e.to_string())?;
    Ok(amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NBL: u128 = DEC;

    #[test]
    fn inflation_moves_toward_the_goal_and_is_clamped() {
        let supply = 1_000_000 * NBL;
        // Under-bonded: rises.
        let up = next_inflation(INFLATION_INITIAL, supply / 10, supply);
        assert!(up > INFLATION_INITIAL);
        // Over-bonded: falls.
        let down = next_inflation(INFLATION_INITIAL, supply * 9 / 10, supply);
        assert!(down < INFLATION_INITIAL);
        // At the goal: unchanged.
        assert_eq!(
            next_inflation(INFLATION_INITIAL, mul_div(supply, GOAL_BONDED, DEC), supply),
            INFLATION_INITIAL
        );
        // A year at 0% bonded moves it by exactly the yearly rate change.
        let mut rate = INFLATION_INITIAL;
        for _ in 0..1000 {
            rate = next_inflation(rate, 0, supply);
        }
        let per_block = INFLATION_RATE_CHANGE / BLOCKS_PER_YEAR;
        assert_eq!(rate, INFLATION_INITIAL + 1000 * per_block);
        // Bounds.
        assert_eq!(next_inflation(INFLATION_MAX, 0, supply), INFLATION_MAX);
        assert_eq!(next_inflation(INFLATION_MIN, supply, supply), INFLATION_MIN);
        assert_eq!(
            next_inflation(INFLATION_INITIAL, 0, 0),
            INFLATION_INITIAL + per_block
        );
    }

    fn setup() -> (Arc<Mutex<PatriciaTrie>>, Arc<ChainStore>) {
        let inner = Arc::new(storage::MemDb::new());
        let chain_store = Arc::new(ChainStore::new(inner.clone()));
        let trie = Arc::new(Mutex::new(PatriciaTrie::new(inner).unwrap()));
        (trie, chain_store)
    }

    fn key(i: u8) -> Vec<u8> {
        ed25519_dalek::SigningKey::from_bytes(&[i; 32])
            .verifying_key()
            .to_bytes()
            .to_vec()
    }

    fn operator(i: u8) -> [u8; 20] {
        crate::accounts::address_of_public_key(&key(i))
    }

    /// Validators 1 (10% commission) and 2 (0%), 100 NBL own stake each.
    async fn seed(trie: &Arc<Mutex<PatriciaTrie>>) -> Vec<ValidatorInfo> {
        let set: Vec<serde_json::Value> = [(1u8, 10u64), (2, 0)]
            .iter()
            .map(|(i, commission)| {
                serde_json::json!({
                    "address": format!("0x{}", hex::encode(operator(*i))),
                    "public_key": hex::encode(key(*i)),
                    "stake": (100 * NBL).to_string(),
                    "commission_rate": commission,
                    "is_active": true,
                    "total_delegated": "0",
                })
            })
            .collect();
        trie.lock()
            .await
            .insert(b"validators", &serde_json::to_vec(&set).unwrap())
            .unwrap();
        init_genesis(trie, 1000 * NBL).await.unwrap();
        [1u8, 2]
            .iter()
            .map(|i| ValidatorInfo {
                public_key: key(*i),
                stake: 100 * NBL,
                slashed: false,
            })
            .collect()
    }

    #[tokio::test]
    async fn provision_is_split_by_stake_and_supply_tracks_it() {
        let (trie, cs) = setup();
        let set = seed(&trie).await;
        let paid = distribute(&trie, &cs, &set).await.unwrap();
        assert_eq!(paid.supply, 1000 * NBL);
        assert_eq!(paid.bonded, 200 * NBL);
        // 20% bonded < 67%: inflation went up from 13%.
        assert!(paid.inflation > INFLATION_INITIAL);
        let expected = mul_div(1000 * NBL, paid.inflation, DEC) / BLOCKS_PER_YEAR;
        assert_eq!(paid.provision, expected);
        // No delegations: each operator gets half (rounded down).
        let a = crate::accounts::load(&cs, &operator(1)).0;
        let b = crate::accounts::load(&cs, &operator(2)).0;
        assert_eq!(a, expected / 2);
        assert_eq!(b, expected / 2);
        assert_eq!(paid.paid, a + b);
        // Next block sees the larger supply; burns reduce it.
        record_burn(&trie, 5 * NBL).await.unwrap();
        let next = distribute(&trie, &cs, &set).await.unwrap();
        assert_eq!(next.supply, 1000 * NBL + paid.paid - 5 * NBL);
    }

    #[tokio::test]
    async fn delegators_earn_after_commission_and_claim_once() {
        let (trie, cs) = setup();
        let set = seed(&trie).await;
        let delegator = [9u8; 20];
        crate::accounts::store(&cs, &delegator, 300 * NBL, 0).unwrap();
        let val1 = operator(1);
        crate::governance_store::apply_delegate(&trie, &cs, delegator, val1, 300 * NBL)
            .await
            .unwrap();
        // Epoch stake of validator 1 is now 400 (100 own + 300 delegated).
        let set = vec![
            ValidatorInfo {
                stake: 400 * NBL,
                ..set[0].clone()
            },
            set[1].clone(),
        ];
        let paid = distribute(&trie, &cs, &set).await.unwrap();
        let share = mul_div(paid.provision, 400, 500);
        let after_commission = share - share / 10;
        let owed = pending_rewards(&trie, &cs, &delegator).await.unwrap();
        // 3/4 of the post-commission share, less rounding dust.
        let exact = after_commission * 3 / 4;
        assert!(
            owed <= exact && exact - owed < 1_000,
            "{} vs {}",
            owed,
            exact
        );
        // The operator got commission, its own quarter and the dust.
        assert_eq!(crate::accounts::load(&cs, &operator(1)).0, share - owed);

        let before = crate::accounts::load(&cs, &delegator).0;
        assert_eq!(claim(&trie, &cs, &delegator).await.unwrap(), owed);
        assert_eq!(crate::accounts::load(&cs, &delegator).0, before + owed);
        // Nothing left to claim.
        assert_eq!(pending_rewards(&trie, &cs, &delegator).await.unwrap(), 0);
        assert_eq!(claim(&trie, &cs, &delegator).await.unwrap(), 0);

        // Undelegating pays what accrued since.
        distribute(&trie, &cs, &set).await.unwrap();
        let owed = pending_rewards(&trie, &cs, &delegator).await.unwrap();
        assert!(owed > 0);
        let before = crate::accounts::load(&cs, &delegator).0;
        crate::staking::undelegate(&trie, &cs, &delegator, &val1, 100 * NBL, 5)
            .await
            .unwrap();
        assert_eq!(crate::accounts::load(&cs, &delegator).0, before + owed);
        assert_eq!(pending_rewards(&trie, &cs, &delegator).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_new_delegation_does_not_earn_past_rewards() {
        let (trie, cs) = setup();
        let set = seed(&trie).await;
        for _ in 0..3 {
            distribute(&trie, &cs, &set).await.unwrap();
        }
        let late = [8u8; 20];
        crate::governance_store::apply_delegate(&trie, &cs, late, operator(2), 50 * NBL)
            .await
            .unwrap();
        assert_eq!(pending_rewards(&trie, &cs, &late).await.unwrap(), 0);
    }

    #[test]
    fn mul_div_does_not_overflow() {
        let supply = 10u128.pow(27);
        assert_eq!(mul_div(supply, INFLATION_MAX, DEC), supply / 5);
        assert_eq!(mul_div(1, 1, 0), 0);
    }
}
