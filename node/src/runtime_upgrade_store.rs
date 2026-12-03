//! Persist and apply runtime upgrades from the state trie.

use crate::runtime_upgrade::{RuntimeUpgradeManager, RuntimeVersion, UpgradeProposal};
use std::sync::Arc;
use storage::trie::PatriciaTrie;
use tokio::sync::Mutex;
use tracing::{info, warn};

pub const RUNTIME_KEY: &[u8] = b"runtime";

fn default_version() -> RuntimeVersion {
    RuntimeVersion {
        spec_name: "nebula".to_string(),
        impl_name: "nebula-node".to_string(),
        authoring_version: 1,
        spec_version: 1,
        impl_version: 1,
    }
}

pub async fn load_or_init(
    trie: &Arc<Mutex<PatriciaTrie>>,
) -> Result<RuntimeUpgradeManager, Box<dyn std::error::Error>> {
    let guard = trie.lock().await;
    if let Some(data) = guard.get(RUNTIME_KEY)? {
        // Corrupt consensus state must stop the block, not be replaced
        // by a fresh seed (which would fork this node from the network).
        return serde_json::from_slice(&data)
            .map_err(|e| format!("stored runtime state is corrupt: {}", e).into());
    }
    drop(guard);

    let state = RuntimeUpgradeManager::new(default_version());
    persist(trie, &state).await?;
    info!("Seeded runtime upgrade manager");
    Ok(state)
}

/// Read-only view: the stored state, or the default if none is stored yet.
/// Never writes (RPC reads must not change state outside a block).
pub async fn load(
    trie: &Arc<Mutex<PatriciaTrie>>,
) -> Result<RuntimeUpgradeManager, Box<dyn std::error::Error>> {
    let guard = trie.lock().await;
    if let Some(data) = guard.get(RUNTIME_KEY)? {
        if let Ok(state) = serde_json::from_slice(&data) {
            return Ok(state);
        }
    }
    Ok(RuntimeUpgradeManager::new(default_version()))
}

pub async fn persist(
    trie: &Arc<Mutex<PatriciaTrie>>,
    state: &RuntimeUpgradeManager,
) -> Result<(), Box<dyn std::error::Error>> {
    let data = serde_json::to_vec(state)?;
    trie.lock().await.insert(RUNTIME_KEY, &data)?;
    Ok(())
}

/// Activate approved upgrades whose activation height has been reached.
pub async fn apply_at_height(
    trie: &Arc<Mutex<PatriciaTrie>>,
    height: u64,
) -> Result<Option<RuntimeVersion>, Box<dyn std::error::Error>> {
    let mut state = load_or_init(trie).await?;
    let pending: Vec<u64> = state
        .pending_upgrades()
        .iter()
        .filter(|p| p.approved && height >= p.activation_height)
        .map(|p| p.id)
        .collect();

    if pending.is_empty() {
        return Ok(None);
    }

    let mut activated = None;
    for id in pending {
        match state.execute_upgrade(id, height) {
            Ok(version) => {
                info!(
                    "Runtime upgrade {} activated at height {} (spec v{})",
                    id, height, version.spec_version
                );
                activated = Some(version);
            }
            Err(e) => warn!(
                "Runtime upgrade {} not applied at height {}: {}",
                id, height, e
            ),
        }
    }

    persist(trie, &state).await?;
    Ok(activated)
}

pub async fn propose_upgrade(
    trie: &Arc<Mutex<PatriciaTrie>>,
    new_version: RuntimeVersion,
    code_hash: [u8; 32],
    activation_height: u64,
    proposer: [u8; 20],
) -> Result<u64, String> {
    let mut state = load_or_init(trie).await.map_err(|e| e.to_string())?;
    let id = state.propose_upgrade(new_version, code_hash, activation_height, proposer)?;
    persist(trie, &state).await.map_err(|e| e.to_string())?;
    Ok(id)
}

pub async fn approve_upgrade(
    trie: &Arc<Mutex<PatriciaTrie>>,
    proposal_id: u64,
) -> Result<(), String> {
    let mut state = load_or_init(trie).await.map_err(|e| e.to_string())?;
    state.approve_upgrade(proposal_id)?;
    persist(trie, &state).await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn list_pending(
    trie: &Arc<Mutex<PatriciaTrie>>,
) -> Result<Vec<UpgradeProposal>, Box<dyn std::error::Error>> {
    let state = load(trie).await?;
    Ok(state.pending_upgrades().to_vec())
}

pub async fn current_version(
    trie: &Arc<Mutex<PatriciaTrie>>,
) -> Result<RuntimeVersion, Box<dyn std::error::Error>> {
    let state = load(trie).await?;
    Ok(state.current_version().clone())
}

/// Err if this binary cannot execute under the chain's active spec; warns
/// while an upgrade it cannot run is scheduled. Called before executing
/// blocks and after committing each one.
pub async fn check_supported(
    trie: &Arc<Mutex<PatriciaTrie>>,
    height: u64,
    warn_upcoming: bool,
) -> Result<(), String> {
    let state = load(trie).await.map_err(|e| e.to_string())?;
    if let Some(reason) = crate::runtime_upgrade::unsupported(state.current_version().spec_version)
    {
        return Err(format!("upgrade required at height {}: {}", height, reason));
    }
    if let Some((at, spec)) = state.next_unsupported().filter(|_| warn_upcoming) {
        warn!(
            "⚠️ Upgrade to spec {} activates after block {} ({} blocks from now); \
             this binary supports up to {} and will stop there",
            spec,
            at,
            at.saturating_sub(height),
            crate::runtime_upgrade::SUPPORTED_SPEC_VERSION
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_upgrade::{SUPPORTED_SPEC_VERSION, UPGRADE_DELAY_BLOCKS};

    fn trie() -> Arc<Mutex<PatriciaTrie>> {
        Arc::new(Mutex::new(
            PatriciaTrie::new(Arc::new(storage::MemDb::new())).unwrap(),
        ))
    }

    fn next_version() -> RuntimeVersion {
        RuntimeVersion {
            spec_version: SUPPORTED_SPEC_VERSION + 1,
            impl_version: SUPPORTED_SPEC_VERSION + 1,
            ..default_version()
        }
    }

    /// An old binary keeps running until the upgrade activates, then stops.
    #[tokio::test]
    async fn old_binary_halts_after_activation_height() {
        let t = trie();
        load_or_init(&t).await.unwrap();
        let at = 100 + UPGRADE_DELAY_BLOCKS;
        let id = propose_upgrade(&t, next_version(), [1; 32], at, [0; 20])
            .await
            .unwrap();
        approve_upgrade(&t, id).await.unwrap();

        // Scheduled but not active: still runs (and warns).
        assert!(check_supported(&t, 100, true).await.is_ok());
        assert_eq!(
            load(&t).await.unwrap().next_unsupported(),
            Some((at, SUPPORTED_SPEC_VERSION + 1))
        );
        apply_at_height(&t, at - 1).await.unwrap();
        assert!(check_supported(&t, at - 1, true).await.is_ok());

        // Block `at` activates it: from here this binary must stop.
        apply_at_height(&t, at).await.unwrap();
        let err = check_supported(&t, at, true).await.unwrap_err();
        assert!(err.contains("upgrade required"), "{}", err);
    }
}
