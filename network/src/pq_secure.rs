//! Post-quantum security upgrade for libp2p connections (`/nebula/pq/1.0.0`),
//! in place of Noise (X25519).
//!
//! **Key exchange: ML-KEM-768 (NIST FIPS 203), in both directions.**
//! 1. I → R: `ek_I`, an ephemeral encapsulation key.
//! 2. R → I: `ek_R` and `ct_R`, an encapsulation to `ek_I`.
//! 3. I → R: `ct_I`, an encapsulation to `ek_R`.
//!
//! The session keys are
//! `HKDF-SHA256(ikm = ss_R ‖ ss_I, salt = transcript hash)`, one key per
//! direction. They are secret as long as either side's ephemeral key is.
//! Everything recorded off the wire stays confidential against an attacker
//! with a quantum computer ("harvest now, decrypt later"). The keys live
//! only for the connection, which gives forward secrecy.
//!
//! **Authentication.** Inside the encrypted channel, each side sends its
//! libp2p identity public key and a signature over
//! `"nebula-pq-auth-v1" ‖ role ‖ transcript hash`. The peer ID comes from
//! that key, exactly as with Noise.
//! - The signature binds the identity to this key exchange, so a
//!   man-in-the-middle cannot splice two handshakes together.
//! - The role byte stops a signature from being reflected back.
//! - The identity key is libp2p's (Ed25519), which libp2p peer IDs require.
//!   Breaking it would take a quantum computer *during* the handshake, to
//!   impersonate a peer; recorded traffic stays safe either way.
//!   Consensus messages, blocks and transactions are signed with ML-DSA on
//!   top of this, so an impersonated peer can still only relay data the
//!   chain authenticates by itself.
//!
//! **Records.** Each record is a 4-byte big-endian length followed by
//! ChaCha20-Poly1305 ciphertext. Plaintext is at most 16 KiB per record,
//! and the nonce is a per-direction counter. A tampered, reordered or
//! replayed record fails authentication and closes the connection.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use futures::future::BoxFuture;
use futures::prelude::*;
use hkdf::Hkdf;
use libp2p::core::upgrade::{InboundUpgrade, OutboundUpgrade, UpgradeInfo};
use libp2p::identity::{Keypair, PublicKey};
use libp2p::PeerId;
use ml_kem::kem::{Decapsulate, Encapsulate};
use ml_kem::{EncodedSizeUser, KemCore, MlKem768};
use sha2::{Digest, Sha256};

pub const PROTOCOL: &str = "/nebula/pq/1.0.0";

/// Plaintext bytes per record.
const MAX_PLAINTEXT: usize = 16 * 1024;
/// Poly1305 tag.
const TAG: usize = 16;
/// Largest handshake message accepted.
const MAX_HANDSHAKE_MSG: usize = 8 * 1024;
const TRANSCRIPT_DOMAIN: &[u8] = b"nebula-pq-transcript-v1";
const AUTH_DOMAIN: &[u8] = b"nebula-pq-auth-v1";
const KEY_INFO: &[u8] = b"nebula-pq-keys-v1";

type Ek = <MlKem768 as KemCore>::EncapsulationKey;

#[derive(Clone)]
pub struct Config {
    keypair: Keypair,
}

impl Config {
    pub fn new(keypair: &Keypair) -> Self {
        Self {
            keypair: keypair.clone(),
        }
    }
}

impl UpgradeInfo for Config {
    type Info = &'static str;
    type InfoIter = std::iter::Once<Self::Info>;

    fn protocol_info(&self) -> Self::InfoIter {
        std::iter::once(PROTOCOL)
    }
}

impl<C> InboundUpgrade<C> for Config
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Output = (PeerId, PqStream<C>);
    type Error = io::Error;
    type Future = BoxFuture<'static, Result<Self::Output, Self::Error>>;

    fn upgrade_inbound(self, socket: C, _: Self::Info) -> Self::Future {
        Box::pin(handshake(socket, self.keypair, Role::Responder))
    }
}

impl<C> OutboundUpgrade<C> for Config
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Output = (PeerId, PqStream<C>);
    type Error = io::Error;
    type Future = BoxFuture<'static, Result<Self::Output, Self::Error>>;

    fn upgrade_outbound(self, socket: C, _: Self::Info) -> Self::Future {
        Box::pin(handshake(socket, self.keypair, Role::Initiator))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Initiator,
    Responder,
}

impl Role {
    fn byte(self) -> u8 {
        match self {
            Role::Initiator => 0,
            Role::Responder => 1,
        }
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

async fn send_msg<C: AsyncWrite + Unpin>(socket: &mut C, msg: &[u8]) -> io::Result<()> {
    socket.write_all(&(msg.len() as u32).to_be_bytes()).await?;
    socket.write_all(msg).await?;
    socket.flush().await
}

async fn recv_msg<C: AsyncRead + Unpin>(socket: &mut C) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    socket.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_HANDSHAKE_MSG {
        return Err(bad("handshake message too large"));
    }
    let mut msg = vec![0u8; len];
    socket.read_exact(&mut msg).await?;
    Ok(msg)
}

fn decode_ek(bytes: &[u8]) -> io::Result<Ek> {
    let encoded = ml_kem::Encoded::<Ek>::try_from(bytes)
        .map_err(|_| bad("bad ML-KEM encapsulation key length"))?;
    Ok(Ek::from_bytes(&encoded))
}

fn decode_ct(bytes: &[u8]) -> io::Result<ml_kem::Ciphertext<MlKem768>> {
    ml_kem::Ciphertext::<MlKem768>::try_from(bytes).map_err(|_| bad("bad ML-KEM ciphertext length"))
}

/// Run the handshake on `socket`; returns the authenticated remote peer and
/// the encrypted stream.
pub async fn handshake<C>(
    mut socket: C,
    keypair: Keypair,
    role: Role,
) -> io::Result<(PeerId, PqStream<C>)>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    let mut rng = rand::rngs::OsRng;
    let (dk, ek) = MlKem768::generate(&mut rng);
    let ek_bytes = ek.as_bytes().to_vec();

    // Key exchange: (ek_I, ek_R, ct_R, ct_I) and both shared secrets.
    let (ek_i, ek_r, ct_r, ct_i, ss_r, ss_i);
    match role {
        Role::Initiator => {
            send_msg(&mut socket, &ek_bytes).await?;
            let reply = recv_msg(&mut socket).await?;
            let ek_len = ek_bytes.len();
            if reply.len() <= ek_len {
                return Err(bad("short handshake reply"));
            }
            let peer_ek = decode_ek(&reply[..ek_len])?;
            let their_ct = decode_ct(&reply[ek_len..])?;
            let (our_ct, our_ss) = peer_ek
                .encapsulate(&mut rng)
                .map_err(|_| bad("ML-KEM encapsulation failed"))?;
            send_msg(&mut socket, &our_ct).await?;
            let their_ss = dk
                .decapsulate(&their_ct)
                .map_err(|_| bad("ML-KEM decapsulation failed"))?;
            ek_i = ek_bytes;
            ek_r = reply[..ek_len].to_vec();
            ct_r = reply[ek_len..].to_vec();
            ct_i = our_ct.to_vec();
            ss_r = their_ss.to_vec();
            ss_i = our_ss.to_vec();
        }
        Role::Responder => {
            let peer_ek_bytes = recv_msg(&mut socket).await?;
            let peer_ek = decode_ek(&peer_ek_bytes)?;
            let (our_ct, our_ss) = peer_ek
                .encapsulate(&mut rng)
                .map_err(|_| bad("ML-KEM encapsulation failed"))?;
            let mut reply = ek_bytes.clone();
            reply.extend_from_slice(&our_ct);
            send_msg(&mut socket, &reply).await?;
            let their_ct_bytes = recv_msg(&mut socket).await?;
            let their_ct = decode_ct(&their_ct_bytes)?;
            let their_ss = dk
                .decapsulate(&their_ct)
                .map_err(|_| bad("ML-KEM decapsulation failed"))?;
            ek_i = peer_ek_bytes;
            ek_r = ek_bytes;
            ct_r = our_ct.to_vec();
            ct_i = their_ct_bytes;
            ss_r = our_ss.to_vec();
            ss_i = their_ss.to_vec();
        }
    }

    let mut t = Sha256::new();
    t.update(TRANSCRIPT_DOMAIN);
    for part in [&ek_i, &ek_r, &ct_r, &ct_i] {
        t.update((part.len() as u32).to_be_bytes());
        t.update(part);
    }
    let transcript: [u8; 32] = t.finalize().into();

    let mut ikm = ss_r;
    ikm.extend_from_slice(&ss_i);
    let hk = Hkdf::<Sha256>::new(Some(&transcript), &ikm);
    let mut okm = [0u8; 64];
    hk.expand(KEY_INFO, &mut okm)
        .map_err(|_| bad("key derivation failed"))?;
    let (i2r, r2i) = okm.split_at(32);
    let (send_key, recv_key) = match role {
        Role::Initiator => (i2r, r2i),
        Role::Responder => (r2i, i2r),
    };
    let mut stream = PqStream::new(socket, send_key, recv_key);

    // Authentication, inside the encrypted channel.
    let auth_message = |r: Role| {
        let mut m = AUTH_DOMAIN.to_vec();
        m.push(r.byte());
        m.extend_from_slice(&transcript);
        m
    };
    let signature = keypair
        .sign(&auth_message(role))
        .map_err(|e| bad(format!("signing the handshake: {}", e)))?;
    let identity = keypair.public().encode_protobuf();
    let mut auth = Vec::with_capacity(8 + identity.len() + signature.len());
    auth.extend_from_slice(&(identity.len() as u32).to_be_bytes());
    auth.extend_from_slice(&identity);
    auth.extend_from_slice(&signature);
    stream.write_all(&(auth.len() as u32).to_be_bytes()).await?;
    stream.write_all(&auth).await?;
    stream.flush().await?;

    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_HANDSHAKE_MSG {
        return Err(bad("authentication message too large"));
    }
    let mut their_auth = vec![0u8; len];
    stream.read_exact(&mut their_auth).await?;
    if their_auth.len() < 4 {
        return Err(bad("short authentication message"));
    }
    let key_len =
        u32::from_be_bytes([their_auth[0], their_auth[1], their_auth[2], their_auth[3]]) as usize;
    let key_bytes = their_auth
        .get(4..4 + key_len)
        .ok_or_else(|| bad("short authentication message"))?;
    let their_sig = &their_auth[4 + key_len..];
    let their_key =
        PublicKey::try_decode_protobuf(key_bytes).map_err(|_| bad("bad peer identity key"))?;
    let their_role = match role {
        Role::Initiator => Role::Responder,
        Role::Responder => Role::Initiator,
    };
    if !their_key.verify(&auth_message(their_role), their_sig) {
        return Err(bad("peer did not authenticate the key exchange"));
    }
    Ok((their_key.to_peer_id(), stream))
}

/// An encrypted, authenticated byte stream over `C`.
pub struct PqStream<C> {
    inner: C,
    send: ChaCha20Poly1305,
    recv: ChaCha20Poly1305,
    send_nonce: u64,
    recv_nonce: u64,
    /// Raw bytes read from `inner`, not yet a whole record.
    read_raw: Vec<u8>,
    /// Decrypted bytes not yet returned, from `read_pos`.
    read_plain: Vec<u8>,
    read_pos: usize,
    /// Encrypted records not yet written to `inner`, from `write_pos`.
    write_buf: Vec<u8>,
    write_pos: usize,
}

fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::from(n)
}

impl<C> PqStream<C> {
    fn new(inner: C, send_key: &[u8], recv_key: &[u8]) -> Self {
        Self {
            inner,
            send: ChaCha20Poly1305::new(Key::from_slice(send_key)),
            recv: ChaCha20Poly1305::new(Key::from_slice(recv_key)),
            send_nonce: 0,
            recv_nonce: 0,
            read_raw: Vec::new(),
            read_plain: Vec::new(),
            read_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
        }
    }

    /// Decrypt one whole record from `read_raw`, if there is one.
    fn take_record(&mut self) -> io::Result<bool> {
        if self.read_raw.len() < 4 {
            return Ok(false);
        }
        let len = u32::from_be_bytes([
            self.read_raw[0],
            self.read_raw[1],
            self.read_raw[2],
            self.read_raw[3],
        ]) as usize;
        if !(TAG..=MAX_PLAINTEXT + TAG).contains(&len) {
            return Err(bad("bad record length"));
        }
        if self.read_raw.len() < 4 + len {
            return Ok(false);
        }
        let plain = self
            .recv
            .decrypt(&nonce(self.recv_nonce), &self.read_raw[4..4 + len])
            .map_err(|_| bad("record failed authentication"))?;
        self.recv_nonce = self
            .recv_nonce
            .checked_add(1)
            .ok_or_else(|| bad("nonce space exhausted"))?;
        self.read_raw.drain(..4 + len);
        self.read_plain = plain;
        self.read_pos = 0;
        Ok(true)
    }
}

impl<C: AsyncRead + Unpin> AsyncRead for PqStream<C> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        loop {
            if this.read_pos < this.read_plain.len() {
                let n = buf.len().min(this.read_plain.len() - this.read_pos);
                buf[..n].copy_from_slice(&this.read_plain[this.read_pos..this.read_pos + n]);
                this.read_pos += n;
                return Poll::Ready(Ok(n));
            }
            if this.take_record()? {
                continue;
            }
            let mut chunk = [0u8; 8192];
            let n = match Pin::new(&mut this.inner).poll_read(cx, &mut chunk) {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            };
            if n == 0 {
                if this.read_raw.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            this.read_raw.extend_from_slice(&chunk[..n]);
        }
    }
}

impl<C: AsyncWrite + Unpin> PqStream<C> {
    /// Write buffered records to `inner`.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.write_pos < self.write_buf.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.write_buf[self.write_pos..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(n)) => self.write_pos += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<C: AsyncWrite + Unpin> AsyncWrite for PqStream<C> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        // One record in flight at a time keeps memory bounded.
        if let Poll::Ready(Err(e)) = this.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        if !this.write_buf.is_empty() {
            return Poll::Pending;
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = buf.len().min(MAX_PLAINTEXT);
        let sealed = this
            .send
            .encrypt(&nonce(this.send_nonce), &buf[..n])
            .map_err(|_| bad("encryption failed"))?;
        this.send_nonce = this
            .send_nonce
            .checked_add(1)
            .ok_or_else(|| bad("nonce space exhausted"))?;
        this.write_buf
            .extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        this.write_buf.extend_from_slice(&sealed);
        // Start sending now; the rest goes out on the next write or flush.
        if let Poll::Ready(Err(e)) = this.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_close(cx),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    async fn pair() -> (
        io::Result<(PeerId, PqStream<impl AsyncRead + AsyncWrite + Unpin>)>,
        io::Result<(PeerId, PqStream<impl AsyncRead + AsyncWrite + Unpin>)>,
        PeerId,
        PeerId,
    ) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (ka, kb) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let (ida, idb) = (ka.public().to_peer_id(), kb.public().to_peer_id());
        let (ra, rb) = tokio::join!(
            handshake(a.compat(), ka, Role::Initiator),
            handshake(b.compat(), kb, Role::Responder)
        );
        (ra, rb, ida, idb)
    }

    #[tokio::test]
    async fn peers_authenticate_and_exchange_data() {
        let (ra, rb, ida, idb) = pair().await;
        let (peer_of_a, mut sa) = ra.unwrap();
        let (peer_of_b, mut sb) = rb.unwrap();
        assert_eq!(peer_of_a, idb);
        assert_eq!(peer_of_b, ida);

        // Larger than one record, both directions at once.
        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let sent = big.clone();
        let writer = async move {
            sa.write_all(&sent).await.unwrap();
            sa.flush().await.unwrap();
            let mut back = [0u8; 5];
            sa.read_exact(&mut back).await.unwrap();
            back
        };
        let reader = async move {
            let mut got = vec![0u8; 200_000];
            sb.read_exact(&mut got).await.unwrap();
            sb.write_all(b"hello").await.unwrap();
            sb.flush().await.unwrap();
            got
        };
        let (back, got) = tokio::join!(writer, reader);
        assert_eq!(got, big);
        assert_eq!(&back, b"hello");
    }

    /// Records cannot be read with the wrong key, and a flipped bit fails
    /// authentication.
    #[test]
    fn records_are_authenticated() {
        let a = PqStream::new((), &[1u8; 32], &[2u8; 32]);
        let mut b = PqStream::new((), &[2u8; 32], &[1u8; 32]);
        let sealed = a.send.encrypt(&nonce(0), b"payload".as_ref()).unwrap();
        let mut record = (sealed.len() as u32).to_be_bytes().to_vec();
        record.extend_from_slice(&sealed);

        b.read_raw = record.clone();
        assert!(b.take_record().unwrap());
        assert_eq!(b.read_plain, b"payload");

        // Replaying the same record: the nonce has moved on.
        b.read_raw = record.clone();
        assert!(b.take_record().is_err());

        let mut c = PqStream::new((), &[2u8; 32], &[1u8; 32]);
        let mut tampered = record;
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        c.read_raw = tampered;
        assert!(c.take_record().is_err());
    }

    /// A peer that sends garbage instead of an encapsulation key is refused.
    #[tokio::test]
    async fn garbage_handshake_is_refused() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut evil = b.compat();
        let victim = tokio::spawn(handshake(
            a.compat(),
            Keypair::generate_ed25519(),
            Role::Responder,
        ));
        send_msg(&mut evil, &[0u8; 10]).await.unwrap();
        assert!(victim.await.unwrap().is_err());
    }
}

#[cfg(test)]
mod speed {
    use super::*;
    use tokio_util::compat::TokioAsyncReadCompatExt;
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn throughput() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (_, mut st) = handshake(s.compat(), Keypair::generate_ed25519(), Role::Responder)
                .await
                .unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let mut n = 0usize;
            while n < 256 << 20 {
                n += st.read(&mut buf).await.unwrap();
            }
        });
        let c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let t = std::time::Instant::now();
        let (_, mut st) = handshake(c.compat(), Keypair::generate_ed25519(), Role::Initiator)
            .await
            .unwrap();
        eprintln!("handshake {:?}", t.elapsed());
        let chunk = vec![7u8; 1 << 20];
        let t = std::time::Instant::now();
        for _ in 0..256 {
            st.write_all(&chunk).await.unwrap();
        }
        st.flush().await.unwrap();
        srv.await.unwrap();
        eprintln!("256 MiB in {:?}", t.elapsed());
    }
}
