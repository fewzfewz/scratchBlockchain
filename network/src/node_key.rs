//! Persistent libp2p identity.
//!
//! The node's peer id used to be regenerated on every start, so bootstrap
//! addresses with `/p2p/<id>` broke on restart and bans keyed by peer id
//! were trivially shed. The key now lives in the data directory, created
//! once (mode 0600 on Unix).

use libp2p::identity::Keypair;
use std::path::Path;

/// Load the key at `path`, or create and save a new Ed25519 key there.
/// A file that exists but does not decode is an error: silently replacing
/// it would change the peer id.
pub fn load_or_create(path: &Path) -> Result<Keypair, String> {
    match std::fs::read(path) {
        Ok(bytes) => Keypair::from_protobuf_encoding(&bytes)
            .map_err(|e| format!("node key {} is unreadable: {}", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = Keypair::generate_ed25519();
            let bytes = key
                .to_protobuf_encoding()
                .map_err(|e| format!("cannot encode node key: {}", e))?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
            }
            write_private(path, &bytes)
                .map_err(|e| format!("cannot write node key {}: {}", path.display(), e))?;
            Ok(key)
        }
        Err(e) => Err(format!("cannot read node key {}: {}", path.display(), e)),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_survives_restart_and_corruption_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key");
        let a = load_or_create(&path).unwrap();
        let b = load_or_create(&path).unwrap();
        assert_eq!(a.public().to_peer_id(), b.public().to_peer_id());

        std::fs::write(&path, b"garbage").unwrap();
        assert!(load_or_create(&path).is_err());
    }
}
