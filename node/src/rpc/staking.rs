//! Validators, delegations, governance and runtime-upgrade reads.

use super::*;

pub(super) async fn handle_runtime_version(
    state_trie: Arc<Mutex<PatriciaTrie>>,
) -> Result<impl warp::Reply, Infallible> {
    match crate::runtime_upgrade_store::current_version(&state_trie).await {
        Ok(version) => Ok(warp::reply::json(&serde_json::json!({
            "version": version,
            // What this node's binary implements: below the chain's (or a
            // scheduled) spec version, it needs upgrading.
            "binary_supported_spec_version": crate::runtime_upgrade::SUPPORTED_SPEC_VERSION,
        }))),
        Err(e) => Ok(warp::reply::json(
            &serde_json::json!({ "error": e.to_string() }),
        )),
    }
}

pub(super) async fn handle_runtime_upgrades(
    state_trie: Arc<Mutex<PatriciaTrie>>,
) -> Result<impl warp::Reply, Infallible> {
    match crate::runtime_upgrade_store::list_pending(&state_trie).await {
        Ok(upgrades) => Ok(warp::reply::json(
            &serde_json::json!({ "upgrades": upgrades }),
        )),
        Err(e) => Ok(warp::reply::json(
            &serde_json::json!({ "error": e.to_string() }),
        )),
    }
}

pub(super) async fn handle_validators(
    state_trie: Arc<Mutex<PatriciaTrie>>,
) -> Result<impl warp::Reply, Infallible> {
    // Validators live in the state trie under the b"validators" key (written at genesis)
    // as a JSON array of ValidatorInfo objects.
    let trie = state_trie.lock().await;
    match trie.get(b"validators") {
        Ok(Some(encoded)) => {
            let vals = serde_json::from_slice::<Vec<ValidatorInfo>>(&encoded).unwrap_or_default();
            let count = vals.len();
            Ok(warp::reply::json(&ValidatorsResponse {
                validators: vals,
                count,
            }))
        }
        _ => {
            // No validators in trie yet
            Ok(warp::reply::json(&ValidatorsResponse {
                validators: vec![],
                count: 0,
            }))
        }
    }
}

/// Staking parameters, the set consensus is using this epoch, and stake
/// waiting to be returned.
pub(super) async fn handle_staking(
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
) -> Result<impl warp::Reply, Infallible> {
    use crate::staking as st;
    let height = chain_store.get_latest_height().ok().flatten().unwrap_or(0);
    let set = st::consensus_set(&state_trie).await.unwrap_or_default();
    let unbonding = st::unbonding_queue(&state_trie).await.unwrap_or_default();
    let epoch_set: Vec<serde_json::Value> = set
        .iter()
        .map(|v| {
            serde_json::json!({
                "public_key": hex::encode(&v.public_key),
                "voting_power": v.stake.to_string(),
            })
        })
        .collect();
    Ok(warp::reply::json(&serde_json::json!({
        "height": height,
        "epoch": height / st::EPOCH_BLOCKS,
        "next_epoch_at": (height / st::EPOCH_BLOCKS + 1) * st::EPOCH_BLOCKS,
        "params": {
            "epoch_blocks": st::EPOCH_BLOCKS,
            "unbonding_blocks": st::UNBONDING_BLOCKS,
            "jail_blocks": st::JAIL_BLOCKS,
            "max_missed_turns": st::MAX_MISSED_TURNS,
            "double_sign_slash_bps": st::DOUBLE_SIGN_SLASH_BPS.to_string(),
            "min_self_stake": st::MIN_SELF_STAKE.to_string(),
        },
        "economics": economics_json(&state_trie, &chain_store, &set).await,
        "epoch_set": epoch_set,
        "epoch_set_hash": hex::encode(common::consensus_types::validator_set_hash(&set)),
        "unbonding": unbonding,
    })))
}

/// Inflation, supply and bonded ratio (fixed-point values as decimals).
async fn economics_json(
    state_trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    set: &[common::consensus_types::ValidatorInfo],
) -> serde_json::Value {
    use crate::economics as ec;
    let (Ok(state), Ok(validators)) = (
        ec::load(state_trie).await,
        crate::governance_store::load_validators(state_trie).await,
    ) else {
        return serde_json::Value::Null;
    };
    let supply = ec::supply(&state, chain_store, &validators);
    let bonded: u128 = set.iter().map(|v| v.stake).sum();
    let inflation: u128 = state.inflation.parse().unwrap_or(0);
    let pct = |x: u128| x as f64 / ec::DEC as f64 * 100.0;
    serde_json::json!({
        "supply": supply.to_string(),
        "bonded": bonded.to_string(),
        "bonded_ratio_percent": pct(ec::mul_div(bonded, ec::DEC, supply)),
        "inflation_percent": pct(inflation),
        "annual_provisions": ec::mul_div(supply, inflation, ec::DEC).to_string(),
        "issued": state.issued,
        "burned": state.burned,
        "params": {
            "inflation_min_percent": pct(ec::INFLATION_MIN),
            "inflation_max_percent": pct(ec::INFLATION_MAX),
            "inflation_rate_change_percent": pct(ec::INFLATION_RATE_CHANGE),
            "goal_bonded_percent": pct(ec::GOAL_BONDED),
            "blocks_per_year": ec::BLOCKS_PER_YEAR.to_string(),
        },
    })
}

pub(super) async fn handle_delegations(
    address_str: String,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
) -> Result<impl warp::Reply, Infallible> {
    let delegations_key = [b"delegations/", address_str.as_bytes()].concat();
    let delegations = chain_store
        .get_state(&delegations_key)
        .ok()
        .flatten()
        .and_then(|encoded| serde_json::from_slice::<Vec<DelegationInfo>>(&encoded).ok())
        .unwrap_or_default();
    let pending = match hex::decode(address_str.trim_start_matches("0x"))
        .ok()
        .and_then(|b| <[u8; 20]>::try_from(b.as_slice()).ok())
    {
        Some(address) => crate::economics::pending_rewards(&state_trie, &chain_store, &address)
            .await
            .unwrap_or(0),
        None => 0,
    };
    Ok(warp::reply::json(&DelegationsResponse {
        delegations,
        address: address_str,
        pending_rewards: pending.to_string(),
    }))
}

pub(super) async fn handle_governance(
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
) -> Result<impl warp::Reply, Infallible> {
    let (state, height) = load_governance_state(&state_trie, &chain_store).await;
    let Some(state) = state else {
        return Ok(warp::reply::json(&governance_empty()));
    };

    let proposals: Vec<serde_json::Value> = state
        .proposals
        .iter()
        .map(|p| proposal_json(p, &state, height))
        .collect();

    let params = &state.params;
    Ok(warp::reply::json(&serde_json::json!({
        "params": {
            "proposal_deposit": params.proposal_deposit.to_string(),
            "voting_period_blocks": params.voting_period_blocks,
            "quorum_threshold_bps": params.quorum_threshold_bps,
            "pass_threshold_bps": params.pass_threshold_bps,
        },
        "treasury": {
            "balance": state.treasury.balance.to_string(),
            "total_collected": state.treasury.total_collected.to_string(),
            "total_spent": state.treasury.total_spent.to_string(),
        },
        "total_stake": state.total_stake.to_string(),
        "next_proposal_id": state.next_proposal_id,
        "height": height,
        "proposals": proposals,
    })))
}

pub(super) async fn handle_proposal(
    id: u64,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
) -> Result<impl warp::Reply, Infallible> {
    let (state, height) = load_governance_state(&state_trie, &chain_store).await;
    let Some(state) = state else {
        return Ok(warp::reply::json(&serde_json::json!({
            "proposal": None::<serde_json::Value>,
            "error": "No governance state",
        })));
    };

    match state.get_proposal(id) {
        Some(proposal) => Ok(warp::reply::json(&serde_json::json!({
            "proposal": proposal_json(proposal, &state, height),
            "error": None::<String>,
        }))),
        None => Ok(warp::reply::json(&serde_json::json!({
            "proposal": None::<serde_json::Value>,
            "error": format!("Proposal {} not found", id),
        }))),
    }
}

pub(super) async fn load_governance_state(
    state_trie: &Mutex<PatriciaTrie>,
    chain_store: &ChainStore,
) -> (Option<ChainGovernance>, u64) {
    let height = chain_store.get_latest_height().unwrap_or(None).unwrap_or(0);
    let guard = state_trie.lock().await;
    let state = guard
        .get(b"governance")
        .ok()
        .flatten()
        .and_then(|data| serde_json::from_slice(&data).ok());
    (state, height)
}

pub(super) fn governance_empty() -> serde_json::Value {
    serde_json::json!({
        "params": { "proposal_deposit": "0", "voting_period_blocks": 0, "quorum_threshold_bps": 0, "pass_threshold_bps": 0 },
        "treasury": { "balance": "0", "total_collected": "0", "total_spent": "0" },
        "total_stake": "0",
        "next_proposal_id": 1,
        "height": 0,
        "proposals": [],
    })
}

pub(super) fn proposal_json(
    p: &Proposal,
    state: &ChainGovernance,
    height: u64,
) -> serde_json::Value {
    let status = state.resolve_status(p, height);
    let total_votes = p.yes_votes + p.no_votes + p.abstain_votes;
    let quorum = (state.total_stake * state.params.quorum_threshold_bps as u128) / 10_000;
    let voters: HashMap<String, String> = p
        .voters
        .iter()
        .map(|(a, c)| (format!("0x{}", a), c.as_str().to_string()))
        .collect();

    serde_json::json!({
        "id": p.id,
        "title": p.title,
        "description": p.description,
        "proposer": format!("0x{}", hex::encode(p.proposer)),
        "status": status_str(&status),
        "start_block": p.start_block,
        "end_block": p.end_block,
        "voting_period_blocks": state.params.voting_period_blocks,
        "yes_votes": p.yes_votes.to_string(),
        "no_votes": p.no_votes.to_string(),
        "abstain_votes": p.abstain_votes.to_string(),
        "total_votes": total_votes.to_string(),
        "quorum": quorum.to_string(),
        "voters": voters,
    })
}

pub(super) fn status_str(s: &ProposalStatus) -> &'static str {
    match s {
        ProposalStatus::Active => "active",
        ProposalStatus::Passed => "passed",
        ProposalStatus::Rejected => "rejected",
        ProposalStatus::Executed => "executed",
    }
}
