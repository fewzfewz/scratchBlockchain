//! Gossipsub peer scoring.
//!
//! Without scoring, a peer that keeps sending invalid messages stays in the
//! mesh and keeps costing every node a decode and signature check. These
//! parameters make invalid deliveries (messages we `Reject`) expensive, cap
//! what good behaviour can earn back, penalize many peers behind one IP
//! (sybils), and feed the node's own reputation in as the application score.
//! Mesh-delivery-rate penalties are off: transaction and block traffic is
//! bursty and low, so they would punish honest peers.

use libp2p::gossipsub::{IdentTopic, PeerScoreParams, PeerScoreThresholds, TopicScoreParams};
use std::time::Duration;

fn topic_params(weight: f64) -> TopicScoreParams {
    TopicScoreParams {
        topic_weight: weight,
        // P1: a little credit for staying in the mesh (max 3600 * 0.01 = 36).
        time_in_mesh_weight: 0.01,
        time_in_mesh_quantum: Duration::from_secs(1),
        time_in_mesh_cap: 3600.0,
        // P2: credit for first deliveries, capped low (max 20).
        first_message_deliveries_weight: 0.5,
        first_message_deliveries_decay: 0.9,
        first_message_deliveries_cap: 40.0,
        // P3/P3b off (see module docs).
        mesh_message_deliveries_weight: 0.0,
        mesh_failure_penalty_weight: 0.0,
        // P4: each invalid message counts squared: 1 → -50, 2 → -200.
        invalid_message_deliveries_weight: -50.0,
        invalid_message_deliveries_decay: 0.9,
        ..TopicScoreParams::default()
    }
}

/// Score parameters and thresholds for the given topics.
pub fn params(topics: &[&str]) -> (PeerScoreParams, PeerScoreThresholds) {
    let mut params = PeerScoreParams {
        topic_score_cap: 50.0,
        // P5: the node's reputation score, in [-100, 100].
        app_specific_weight: 1.0,
        // P6: more than 4 peers behind one IP costs (n - 4)^2 * 10.
        ip_colocation_factor_weight: -10.0,
        ip_colocation_factor_threshold: 4.0,
        ..PeerScoreParams::default()
    };
    for t in topics {
        params
            .topics
            .insert(IdentTopic::new(*t).hash(), topic_params(1.0));
    }
    let thresholds = PeerScoreThresholds {
        // Below this we stop gossiping to / accepting gossip from the peer,
        gossip_threshold: -20.0,
        // stop publishing to it,
        publish_threshold: -60.0,
        // and ignore everything it sends.
        graylist_threshold: -90.0,
        accept_px_threshold: 20.0,
        opportunistic_graft_threshold: 5.0,
    };
    (params, thresholds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_are_valid() {
        let (p, t) = params(&["a", "b"]);
        p.validate().unwrap();
        t.validate().unwrap();
        assert_eq!(p.topics.len(), 2);
    }
}
