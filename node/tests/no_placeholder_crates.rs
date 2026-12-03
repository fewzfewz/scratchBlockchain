//! H8: the `da`, `zk` and `rollup` crates are placeholders (SHA-256 standing
//! in for KZG commitments and ZK proofs). The node must not link them,
//! directly or through another crate.

use std::collections::{BTreeMap, BTreeSet};

const FORBIDDEN: [&str; 3] = ["da", "zk", "rollup"];

/// package name -> dependency names, from Cargo.lock.
fn lock_graph() -> BTreeMap<String, Vec<String>> {
    let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"))
        .unwrap_or_else(|e| panic!("cannot read Cargo.lock: {e}"));
    let mut graph = BTreeMap::new();
    for pkg in lock.split("[[package]]").skip(1) {
        let mut name = None;
        let mut deps = Vec::new();
        let mut in_deps = false;
        for line in pkg.lines() {
            let line = line.trim();
            if let Some(n) = line.strip_prefix("name = ") {
                name = Some(n.trim_matches('"').to_string());
            } else if line.starts_with("dependencies = [") {
                in_deps = true;
            } else if in_deps && line == "]" {
                in_deps = false;
            } else if in_deps {
                // "name", or "name version" when several versions exist.
                let dep = line.trim_matches(|c| c == '"' || c == ',');
                if let Some(d) = dep.split_whitespace().next() {
                    deps.push(d.to_string());
                }
            }
        }
        if let Some(n) = name {
            graph.entry(n).or_insert_with(Vec::new).extend(deps);
        }
    }
    graph
}

#[test]
fn node_does_not_link_placeholder_crates() {
    let graph = lock_graph();
    let mut seen = BTreeSet::new();
    let mut stack = vec!["node".to_string()];
    while let Some(pkg) = stack.pop() {
        if !seen.insert(pkg.clone()) {
            continue;
        }
        assert!(
            !FORBIDDEN.contains(&pkg.as_str()),
            "the node depends on the placeholder crate `{pkg}`"
        );
        stack.extend(graph.get(&pkg).cloned().unwrap_or_default());
    }
    assert!(seen.len() > 10, "dependency graph not found in Cargo.lock");
}
