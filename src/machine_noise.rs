//! Machine-link Noise XX handshake + Ed25519 home identity (library only).
//!
//! # Sourced shape
//!
//! The upstream TS sources are not present in this checkout
//! (`docs/r23-iroh.md:11–17`), so the layout below is taken from the
//! upstream files read for this round (`anomalyco/opencode` `dev`
//! branch, `packages/core/src/machine/`):
//!
//! - Pattern: `Noise_XX_25519_AESGCM_SHA256`, Noise revision 34
//!   (`noise.ts:7,13`). **Not** `ChaChaPoly_BLAKE2s` and not
//!   `ChaChaPoly_SHA256`: the cipher is AES-256-GCM (12-byte nonce,
//!   16-byte tag, §12.3 of `noise.ts:310–333`) and the hash/HKDF/HMAC
//!   is SHA-256. XX message tokens are `[e]`, `[e, ee, s, es]`,
//!   `[s, se]` (`noise.ts:15`), so neither side needs the peer's
//!   static key up front; `remote_static` becomes available once the
//!   message carrying it has been read and authenticated.
//! - Prologue: the ASCII bytes `opencode-link-v1` (`link.ts:46`),
//!   passed as the Noise prologue by both `Link.accept` (responder,
//!   `link.ts:490`) and `Link.dial` (initiator, `link.ts:527`). It is
//!   a fixed application-context string, not carrier/transport data:
//!   the carrier (WebSocket or Iroh, 2-byte-BE framing, see
//!   `crate::machine_carrier`) is below this layer and contributes
//!   nothing to the handshake hash. The related signed-message
//!   prefixes `opencode-link-v1/home:` and
//!   `opencode-link-v1/machine:` (`link.ts:47–48`) are reserved here
//!   as [`HOME_PREFIX`] / [`MACHINE_PREFIX`] for the future link-proof
//!   layer; this module does not build those proofs.
//! - Identity: a raw 32-byte Ed25519 seed derives the keypair
//!   (`identity.ts:56–66`, via PKCS8/SPKI wrapping of the seed; the
//!   RFC 8032 seeding `ed25519-dalek` performs is the same derivation).
//!   The 32-byte public key is the home identity: in a join it is the
//!   `home` field, base64url-encoded without padding
//!   (`join.ts:14–20` via `docs/r17-iroh.md:265–275`), and for Iroh it
//!   is also the endpoint id (`identity.ts:36–37`). This module takes
//!   the seed as input and performs no I/O: upstream persistence
//!   (file `machine/home-key` mode 0600, or KV `machine.home-key`
//!   base64url, `identity.ts:11–12,113–139,163–177`) is not done here.
//!
//! # Known-answer tests
//!
//! Upstream `machine-noise.test.ts:48–94` reproduces every published
//! `Noise_XX_25519_AESGCM_SHA256` vector from the `snow` crate's
//! `tests/vectors/cacophony.txt` and `snow.txt` (fixture
//! `noise-xx-vectors.json`, copied from snow commit
//! `8ac60f51cfe3e010c84f0a454cc575ad9204fa12`). Both vectors are
//! embedded in this module's tests and driven through the public
//! constructors below plus snow's hidden
//! `fixed_ephemeral_key_for_testing_only` builder hook (the analogue
//! of upstream's `Options.ephemeral`, `noise.ts:80–88`, which exists
//! only for reproducing published vectors). Production constructors
//! always use fresh ephemeral keys generated inside snow.
//!
//! # Not done here (intentional)
//!
//! Library groundwork, **not reachable from any route**: no link
//! proofs (the `home key ‖ sign(home, HOME‖static‖h1)` message-2 and
//! `worker key ‖ sign(worker, MACHINE‖static‖h2) ‖ flag ‖ secret`
//! message-3 payloads of `link.ts:25–28,482–508,520–546`, nor the
//! admit/join-secret authentication behind them), no hello
//! parsing, and no carrier/transport wiring. Those remain legs
//! 3–8 (`docs/r23-iroh.md:94`). Transport rekeying landed here
//! (per-direction counters, automatic rekey at
//! [`REKEY_INTERVAL`], upstream `link.ts:59` + `frames.ts:183–206`
//! `Frames.rekeying`): snow 0.10's stateful `TransportState`
//! exposes the §4.2/§5.1 default rekey as `rekey_outgoing` /
//! `rekey_incoming` (nonce kept, `ENCRYPT(k, 2^64−1, "", zeros[32])`
//! first 32 bytes), which is byte-identical to upstream
//! `noise.ts` cipherstate `rekey`. Snow 0.10.0's `TransportState`
//! has no key getter/constructor, so after finishing the handshake
//! [`Handshake::into_transport_with_rekey_interval`] takes the two
//! initial split keys from snow's `risky-raw-split` raw split and
//! owns the AES-GCM CipherStates itself. [`Transport::snapshot`]
//! therefore carries both keys and nonces, and [`Transport::restore`]
//! rebuilds the cipher states byte-for-byte (`Noise.restoreTransport`,
//! `noise.ts:206–221`; `link.ts:77–88`) — including across rekeys and
//! cold boots (`tunnel_ws::MachineLinkResponder::resume`). The
//! intermediate [`Handshake::handshake_hash`] and
//! [`Handshake::remote_static`] accessors are exposed precisely so
//! the link layer can sign/verify `h1`/`h2` at the same steps
//! upstream does.
//!
//! One deliberate divergence: upstream `Identity.verify`
//! (`identity.ts:72–89`) accepts small-order and non-canonically
//! encoded public keys (Node/OpenSSL semantics). [`Identity::verify`]
//! uses `ed25519-dalek`'s `VerifyingKey::from_bytes`, which rejects
//! small-order keys at construction, so such keys verify as `false`
//! here. Honest keys (every key this module derives) are unaffected.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use std::fmt;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};

/// Noise protocol name: XX pattern, X25519 DH, AES-256-GCM cipher,
/// SHA-256 hash (`noise.ts:13`).
#[allow(dead_code)]
pub const PATTERN_NAME: &str = "Noise_XX_25519_AESGCM_SHA256";

/// Noise prologue for machine links: `link.ts:46`.
#[allow(dead_code)]
pub const PROLOGUE: &[u8] = b"opencode-link-v1";

/// Home-proof signing prefix, reserved for the future link layer
/// (`link.ts:47`).
#[allow(dead_code)]
pub const HOME_PREFIX: &[u8] = b"opencode-link-v1/home:";

/// Machine-proof signing prefix, reserved for the future link layer
/// (`link.ts:48`).
#[allow(dead_code)]
pub const MACHINE_PREFIX: &[u8] = b"opencode-link-v1/machine:";

/// Raw key/result length for X25519 keys, Ed25519 seeds and Ed25519
/// public keys (`noise.ts:11`, `identity.ts:13–14`).
#[allow(dead_code)]
pub const KEY_LEN: usize = 32;

/// Ed25519 signature length (`identity.ts:15`).
#[allow(dead_code)]
pub const SIGNATURE_LEN: usize = 64;

/// AEAD tag length appended to every encrypted Noise message
/// (`noise.ts:12`; also `link.ts:51`).
#[allow(dead_code)]
pub const TAG_LEN: usize = 16;

/// Maximum Noise message size in bytes (`noise.ts:14`).
#[allow(dead_code)]
pub const MAX_MESSAGE_LEN: usize = 65_535;

/// Upstream link message-1 length with an empty payload: just the
/// initiator ephemeral public key (`link.ts:25,54`).
#[allow(dead_code)]
pub const LINK_FIRST_LEN: usize = KEY_LEN;

/// Upstream link message-2 length (192 bytes) when its payload is
/// the home proof `key ‖ signature` (96 bytes): `32 (e) + 48 (s) +
/// 96 + 16 (payload tag)` (`link.ts:26,55`).
#[allow(dead_code)]
pub const LINK_SECOND_LEN: usize = KEY_LEN + KEY_LEN + TAG_LEN + (KEY_LEN + SIGNATURE_LEN) + TAG_LEN;

/// Upstream link message-3 length (193 bytes) when its payload is
/// the machine proof `key ‖ signature ‖ flag ‖ secret` (129 bytes):
/// `48 (s) + 129 + 16 (payload tag)` (`link.ts:27–28,56`).
#[allow(dead_code)]
pub const LINK_THIRD_LEN: usize = KEY_LEN + TAG_LEN + (KEY_LEN + SIGNATURE_LEN + 1 + KEY_LEN) + TAG_LEN;

/// Transport messages per direction per AES-GCM key before rekey:
/// `2^20` (`link.ts:59` `REKEY_INTERVAL`; the comment there: 2^20
/// frames of at most 64 KiB is 64 GiB per key). Each direction
/// counts its own messages, the welcome included; nothing on the
/// wire signals a rekey (`frames.ts:183–186`).
pub const REKEY_INTERVAL: u64 = 1 << 20;

/// The reserved Noise nonce `2^64 − 1` (`noise.ts` `MAX_NONCE`):
/// never used for a message; the §4.2 default rekey encrypts the
/// zero key block under it. Snow rejects it as a message nonce
/// (`validate_nonce`, `cipherstate.rs` in snow 0.10.0).
#[allow(dead_code)]
pub const RESERVED_NONCE: u64 = u64::MAX;

/// Messages counted since a direction's last rekey, derived from
/// a snapshot nonce: upstream `Link.resume` seeds its rekey
/// counters as `nonce % interval` (`link.ts:411–414`), exact
/// however large the nonce because nonces start at 0 and step
/// once per message (rekey keeps the nonce).
///
/// `interval` must be non-zero (constructors reject 0); this
/// helper itself returns `nonce` unchanged for a 0 interval.
#[allow(dead_code)] // exercised by tests / future restore wiring
#[must_use]
pub fn count_since_rekey(nonce: u64, interval: u64) -> u64 {
    if interval == 0 { nonce } else { nonce % interval }
}

/// Typed failures for identity derivation, key handling and the
/// Noise handshake/transport operations in this module.
#[derive(Debug)]
#[allow(dead_code)]
pub enum MachineNoiseError {
    /// A fixed-length key was the wrong size.
    InvalidKeyLength {
        /// Field name (`"seed"`, `"static_private_key"`, …).
        field: &'static str,
        /// Actual length in bytes.
        len: usize,
        /// Required length in bytes.
        expected: usize,
    },
    /// A message or plaintext exceeds the Noise limits: handshake
    /// messages are capped at [`MAX_MESSAGE_LEN`], transport
    /// plaintexts at `MAX_MESSAGE_LEN − TAG_LEN`.
    MessageTooLong {
        /// Actual length that was rejected.
        len: usize,
    },
    /// The operation was called out of step, or after a failure
    /// ended the handshake/cipher (upstream `WrongStep`,
    /// `noise.ts:47`). Snow itself does not latch failures that
    /// way, so the wrappers in this module do it explicitly.
    WrongStep,
    /// The underlying `snow` handshake/transport operation failed
    /// (decrypt failure, buffer too short, RNG, …).
    Snow(snow::Error),
    /// A rekey interval of 0 was requested. Upstream's
    /// `Fixed.rekeyInterval` (`link.ts:140`) is likewise only
    /// meaningful positive; modulo-by-zero in the counting rule
    /// (`frames.ts:194,201`) has no reading.
    InvalidRekeyInterval {
        /// The rejected interval.
        interval: u64,
    },
    /// A transport snapshot carried the reserved nonce `2^64 - 1`
    /// (upstream `restoreTransport` `BadNonce`, `noise.ts:211–220`).
    InvalidNonce {
        /// The rejected nonce.
        nonce: u64,
    },
}

impl fmt::Display for MachineNoiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeyLength { field, len, expected } => {
                write!(f, "{field} must be {expected} bytes, got {len}")
            }
            Self::MessageTooLong { len } => write!(f, "message of {len} bytes exceeds Noise maximum"),
            Self::WrongStep => write!(f, "noise operation called out of step or after a failure"),
            Self::Snow(err) => write!(f, "noise operation failed: {err}"),
            Self::InvalidRekeyInterval { interval } => write!(f, "rekey interval must be positive, got {interval}"),
            Self::InvalidNonce { nonce } => write!(f, "transport nonce is spent or reserved: {nonce}"),
        }
    }
}

impl std::error::Error for MachineNoiseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Snow(err) => Some(err),
            Self::MessageTooLong { .. }
            | Self::InvalidKeyLength { .. }
            | Self::WrongStep
            | Self::InvalidRekeyInterval { .. }
            | Self::InvalidNonce { .. } => None,
        }
    }
}

fn key_array(field: &'static str, bytes: &[u8]) -> Result<[u8; KEY_LEN], MachineNoiseError> {
    let len = bytes.len();
    <[u8; KEY_LEN]>::try_from(bytes).map_err(|_| MachineNoiseError::InvalidKeyLength {
        field,
        len,
        expected: KEY_LEN,
    })
}

/// Unpadded base64url encoding (alphabet `A–Z a–z 0–9 - _`), the form
/// upstream uses for the join `home` key (`Buffer.toString("base64url")`,
/// `identity.ts:168` for the KV seed). 32 bytes encode to 43 chars.
#[allow(dead_code)]
pub fn base64url_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 0x3f] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 0x3f] as char);
        }
    }
    out
}

/// An Ed25519 signing identity derived from a raw 32-byte seed: the
/// home key upstream (`identity.ts:56–66`), or a worker/machine key
/// on its side of a link. The seed never leaves this module except
/// through [`Identity::seed`], which upstream exposes for the Iroh
/// endpoint binding (`identity.ts:36–37`).
#[allow(dead_code)]
pub struct Identity {
    signing: SigningKey,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render the seed/signing key itself.
        write!(f, "Identity(public_key={})", base64url_encode(&self.public_key()))
    }
}

#[allow(dead_code)]
impl Identity {
    /// Derive the keypair for a raw 32-byte Ed25519 seed, exactly as
    /// upstream `Identity.fromSeed` (`identity.ts:56–66`).
    ///
    /// # Errors
    /// [`MachineNoiseError::InvalidKeyLength`] unless `seed` is
    /// exactly 32 bytes (upstream throws a `RangeError` programmer
    /// error; callers there check the length first).
    pub fn from_seed(seed: &[u8]) -> Result<Self, MachineNoiseError> {
        let seed = key_array("seed", seed)?;
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
        })
    }

    /// Derive the keypair for a 32-byte seed given by value.
    #[must_use]
    pub fn from_seed_array(seed: [u8; KEY_LEN]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    /// The raw seed this identity was derived from, for the Iroh
    /// endpoint binding whose endpoint id is the public key
    /// (`identity.ts:36–37`).
    #[must_use]
    pub fn seed(&self) -> [u8; KEY_LEN] {
        self.signing.to_bytes()
    }

    /// The 32-byte Ed25519 public key: the home identity bytes.
    #[must_use]
    pub fn public_key(&self) -> [u8; KEY_LEN] {
        *self.signing.verifying_key().as_bytes()
    }

    /// The public key as unpadded base64url (43 chars), the join
    /// string's `home` form (`join.ts:14–20`).
    #[must_use]
    pub fn home_b64url(&self) -> String {
        base64url_encode(&self.public_key())
    }

    /// Sign `bytes` (64-byte Ed25519 signature), as upstream
    /// `Identity.Key.sign` (`identity.ts:64`).
    #[must_use]
    pub fn sign(&self, bytes: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.signing.sign(bytes).to_bytes()
    }

    /// Whether `signature` is `public_key`'s Ed25519 signature of
    /// `bytes`. Returns `false`, never an error, for malformed
    /// lengths or keys, mirroring upstream `Identity.verify`
    /// (`identity.ts:76–89`) — subject to the small-order divergence
    /// documented at the module level.
    #[must_use]
    pub fn verify(public_key: &[u8], bytes: &[u8], signature: &[u8]) -> bool {
        let (Ok(public_key), Ok(signature)) = (key_array("public_key", public_key), <[u8; SIGNATURE_LEN]>::try_from(signature)) else {
            return false;
        };
        let Ok(verifying) = VerifyingKey::from_bytes(&public_key) else {
            return false;
        };
        verifying.verify(bytes, &Signature::from_bytes(&signature)).is_ok()
    }
}

/// A raw X25519 keypair for a Noise static key (`noise.ts:64–69`).
/// The private half is a secret: `Debug` redacts it.
#[allow(dead_code)]
pub struct X25519KeyPair {
    /// 32-byte public key, sent (encrypted) as the static key.
    pub public_key: [u8; KEY_LEN],
    /// 32-byte private key.
    pub private_key: [u8; KEY_LEN],
}

impl fmt::Debug for X25519KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "X25519KeyPair(public_key={}, private_key=<redacted>)",
            base64url_encode(&self.public_key)
        )
    }
}

/// Generate a fresh X25519 static keypair from the OS RNG via snow
/// (upstream `Noise.generateKeyPair`, `noise.ts:88`).
///
/// # Errors
/// [`MachineNoiseError::Snow`] if the RNG/DH resolver fails, or
/// [`MachineNoiseError::InvalidKeyLength`] if snow returns a key of
/// unexpected length.
#[allow(dead_code)]
pub fn generate_key_pair() -> Result<X25519KeyPair, MachineNoiseError> {
    let params = pattern_params()?;
    let keypair = snow::Builder::new(params).generate_keypair().map_err(MachineNoiseError::Snow)?;
    Ok(X25519KeyPair {
        public_key: key_array("generated_public_key", &keypair.public)?,
        private_key: key_array("generated_private_key", &keypair.private)?,
    })
}

fn pattern_params() -> Result<snow::params::NoiseParams, MachineNoiseError> {
    PATTERN_NAME.parse().map_err(MachineNoiseError::Snow)
}

fn build_handshake(
    initiator: bool,
    static_private: &[u8],
    prologue: &[u8],
    ephemeral_private: Option<&[u8]>,
) -> Result<snow::HandshakeState, MachineNoiseError> {
    let static_private = key_array("static_private_key", static_private)?;
    if let Some(ephemeral) = ephemeral_private {
        key_array("ephemeral_private_key", ephemeral)?;
    }
    let mut builder = snow::Builder::new(pattern_params()?)
        .local_private_key(&static_private)
        .map_err(MachineNoiseError::Snow)?
        .prologue(prologue)
        .map_err(MachineNoiseError::Snow)?;
    if let Some(ephemeral) = ephemeral_private {
        // Test vectors only: production constructors pass `None` and
        // snow generates a fresh ephemeral per handshake.
        builder = builder.fixed_ephemeral_key_for_testing_only(ephemeral);
    }
    if initiator {
        builder.build_initiator()
    } else {
        builder.build_responder()
    }
    .map_err(MachineNoiseError::Snow)
}

/// One side of a `Noise_XX_25519_AESGCM_SHA256` handshake
/// (`noise.ts:91–230` `Noise.handshake`). Bytes are copied in and
/// out like upstream: callers may reuse their buffers freely.
///
/// Step order is snow's state machine: the initiator writes
/// messages 1 and 3, the responder writes message 2; any failure
/// ends the handshake. Snow does not latch a failed step the way
/// upstream does (`noise.ts:60–61,132,145`), so this wrapper sets
/// its own `failed` flag on any snow error and answers
/// [`MachineNoiseError::WrongStep`] thereafter.
#[allow(dead_code)]
pub struct Handshake {
    state: snow::HandshakeState,
    initiator: bool,
    failed: bool,
}

impl fmt::Debug for Handshake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Handshake(finished={})", self.state.is_handshake_finished())
    }
}

#[allow(dead_code)]
impl Handshake {
    /// Start the initiator side (the dialling side, `Link.dial`)
    /// with the upstream link prologue [`PROLOGUE`].
    ///
    /// # Errors
    /// [`MachineNoiseError::InvalidKeyLength`] unless the static
    /// private key is 32 bytes; [`MachineNoiseError::Snow`] if snow
    /// refuses to build the state.
    pub fn new_initiator(static_private: &[u8]) -> Result<Self, MachineNoiseError> {
        Self::initiator_with_prologue(static_private, PROLOGUE)
    }

    /// Start the responder side (the home side, `Link.accept` /
    /// `Link.serve`) with the upstream link prologue [`PROLOGUE`].
    ///
    /// # Errors
    /// Same failures as [`Handshake::new_initiator`].
    pub fn new_responder(static_private: &[u8]) -> Result<Self, MachineNoiseError> {
        Self::responder_with_prologue(static_private, PROLOGUE)
    }

    /// Start the initiator side with an explicit prologue. Exists
    /// for published test vectors, whose prologues differ per vector;
    /// production link code uses [`Handshake::new_initiator`].
    ///
    /// # Errors
    /// Same failures as [`Handshake::new_initiator`].
    pub fn initiator_with_prologue(static_private: &[u8], prologue: &[u8]) -> Result<Self, MachineNoiseError> {
        Ok(Self {
            state: build_handshake(true, static_private, prologue, None)?,
            initiator: true,
            failed: false,
        })
    }

    /// Start the responder side with an explicit prologue. See
    /// [`Handshake::initiator_with_prologue`].
    ///
    /// # Errors
    /// Same failures as [`Handshake::new_initiator`].
    pub fn responder_with_prologue(static_private: &[u8], prologue: &[u8]) -> Result<Self, MachineNoiseError> {
        Ok(Self {
            state: build_handshake(false, static_private, prologue, None)?,
            initiator: false,
            failed: false,
        })
    }

    /// Write the next handshake message carrying `payload`
    /// (`noise.ts` `write`, §5.3 `WriteMessage`).
    ///
    /// # Errors
    /// [`MachineNoiseError::MessageTooLong`] if `payload` alone
    /// exceeds the maximum message size; otherwise
    /// [`MachineNoiseError::Snow`] for a wrong-step call or a payload
    /// that does not fit the remaining message budget at this step.
    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, MachineNoiseError> {
        if self.failed {
            return Err(MachineNoiseError::WrongStep);
        }
        if payload.len() > MAX_MESSAGE_LEN {
            return Err(MachineNoiseError::MessageTooLong { len: payload.len() });
        }
        let mut out = vec![0u8; MAX_MESSAGE_LEN];
        let len = match self.state.write_message(payload, &mut out) {
            Ok(len) => len,
            Err(err) => {
                self.failed = true;
                return Err(MachineNoiseError::Snow(err));
            }
        };
        out.truncate(len);
        Ok(out)
    }

    /// Read the peer's next handshake message, returning its payload
    /// (`noise.ts` `read`, §5.3 `ReadMessage`). Message 1's ephemeral
    /// is unauthenticated by itself; authentication binds when
    /// message 2 is read, exactly as upstream's tamper tests pin.
    ///
    /// # Errors
    /// [`MachineNoiseError::MessageTooLong`] if `message` exceeds
    /// [`MAX_MESSAGE_LEN`]; otherwise [`MachineNoiseError::Snow`]
    /// for a wrong-step call or any authentication/length failure.
    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>, MachineNoiseError> {
        if self.failed {
            return Err(MachineNoiseError::WrongStep);
        }
        if message.len() > MAX_MESSAGE_LEN {
            return Err(MachineNoiseError::MessageTooLong { len: message.len() });
        }
        let mut out = vec![0u8; MAX_MESSAGE_LEN];
        let len = match self.state.read_message(message, &mut out) {
            Ok(len) => len,
            Err(err) => {
                self.failed = true;
                return Err(MachineNoiseError::Snow(err));
            }
        };
        out.truncate(len);
        Ok(out)
    }

    /// The peer's authenticated static public key, once the message
    /// carrying it has been read (`noise.ts` `remoteStatic`).
    #[must_use]
    pub fn remote_static(&self) -> Option<[u8; KEY_LEN]> {
        if self.failed {
            return None;
        }
        self.state
            .get_remote_static()
            .and_then(|bytes| <[u8; KEY_LEN]>::try_from(bytes).ok())
    }

    /// The handshake hash `h` so far: after message 1 both sides
    /// hold `h1`, after message 2 both hold `h2`, and at completion
    /// it is the channel binding (`link.ts:31`, `noise.ts:195–200`).
    /// Always 32 bytes for SHA-256.
    #[must_use]
    pub fn handshake_hash(&self) -> [u8; KEY_LEN] {
        <[u8; KEY_LEN]>::try_from(self.state.get_handshake_hash()).unwrap_or([0u8; KEY_LEN])
    }

    /// Whether all three handshake messages have been exchanged.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// Split into the two transport ciphers (§5.2 Split, once),
    /// rekeying each direction every [`REKEY_INTERVAL`] messages.
    ///
    /// # Errors
    /// [`MachineNoiseError::Snow`] unless the handshake is finished.
    pub fn into_transport(self) -> Result<Transport, MachineNoiseError> {
        self.into_transport_with_rekey_interval(REKEY_INTERVAL)
    }

    /// Split into transport ciphers with an explicit per-direction
    /// rekey interval — upstream `Fixed.rekeyInterval`
    /// (`link.ts:140`), which production callers never set and
    /// tests shorten (the upstream rekey tests do the same).
    ///
    /// # Errors
    /// [`MachineNoiseError::InvalidRekeyInterval`] for interval
    /// 0; [`MachineNoiseError::Snow`] unless the handshake is
    /// finished.
    pub fn into_transport_with_rekey_interval(mut self, interval: u64) -> Result<Transport, MachineNoiseError> {
        if interval == 0 {
            return Err(MachineNoiseError::InvalidRekeyInterval { interval });
        }
        if self.failed {
            return Err(MachineNoiseError::WrongStep);
        }
        // Snow's raw split exposes the two initial CipherState keys (the
        // `risky-raw-split` API; upstream's `Noise.split` hands out both).
        // Validate completion through snow's own transition so an unfinished
        // handshake reports the same error as before, then keep our own
        // AES-GCM cipher states so snapshots can carry keys across a cold
        // boot (`Noise.restoreTransport`, `noise.ts:206–221`).
        let (initiator_to_responder, responder_to_initiator) = self.state.dangerously_get_raw_split();
        self.state.into_transport_mode().map_err(MachineNoiseError::Snow)?;
        let (send_key, receive_key) = if self.initiator {
            (initiator_to_responder, responder_to_initiator)
        } else {
            (responder_to_initiator, initiator_to_responder)
        };
        Ok(Transport::new(send_key, receive_key, interval, 0, 0))
    }
}

/// AES-GCM for one Noise transport message (§12.3): 32 zero bits then the
/// 64-bit big-endian nonce, empty associated data, tag appended (matches
/// snow's `CipherAesGcm` resolver and upstream `noise.ts` `encrypt`).
fn aes_gcm_encrypt(key: &[u8; KEY_LEN], nonce: u64, plaintext: &[u8]) -> Result<Vec<u8>, ()> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ())?;
    let mut nonce_bytes = [0_u8; 12];
    nonce_bytes[4..].copy_from_slice(&nonce.to_be_bytes());
    let mut out = vec![0_u8; plaintext.len() + TAG_LEN];
    out[..plaintext.len()].copy_from_slice(plaintext);
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce_bytes), &[], &mut out[..plaintext.len()])
        .map_err(|_| ())?;
    out[plaintext.len()..].copy_from_slice(&tag);
    Ok(out)
}

fn aes_gcm_decrypt(key: &[u8; KEY_LEN], nonce: u64, ciphertext: &[u8]) -> Result<Vec<u8>, ()> {
    if ciphertext.len() < TAG_LEN {
        return Err(());
    }
    let (body, tag) = ciphertext.split_at(ciphertext.len() - TAG_LEN);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ())?;
    let mut nonce_bytes = [0_u8; 12];
    nonce_bytes[4..].copy_from_slice(&nonce.to_be_bytes());
    let mut out = body.to_vec();
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(&nonce_bytes), &[], &mut out, aes_gcm::Tag::from_slice(tag))
        .map_err(|_| ())?;
    Ok(out)
}

/// §4.2 default REKEY: k = first 32 bytes of ENCRYPT(k, maxnonce, zerolen,
/// zeros[32]); nonce kept (`noise.ts:296–299`, snow `Cipher::rekey`).
fn aes_gcm_rekey(key: &mut [u8; KEY_LEN]) {
    let ciphertext = aes_gcm_encrypt(key, RESERVED_NONCE, &[0_u8; KEY_LEN]).expect("rekey encrypts zeros");
    key.copy_from_slice(&ciphertext[..KEY_LEN]);
}

/// The two transport `CipherStates` after a finished handshake
/// (`noise.ts` `Transport`): one sending, one receiving, each
/// strictly in order — a replayed or reordered message fails.
///
/// Rekeying is built in, exactly upstream `Frames.rekeying`
/// (`frames.ts:187–206`): each direction counts its own
/// successful messages (welcome included — the first transport
/// message a side encrypts/decrypts counts), and after the
/// `interval`-th, 2·`interval`-th, … message that direction
/// rekeys (sender once it has encrypted that message, receiver
/// once it has decrypted it). The AES-GCM cipher state is owned
/// here (initial split keys from snow's raw split), so
/// [`Transport::snapshot`] carries both keys and nonces and
/// [`Transport::restore`] rebuilds it byte-for-byte in a new
/// process (upstream `Noise.restoreTransport`, `noise.ts:206–221`,
/// `link.ts:77–88`).
#[allow(dead_code)]
pub struct Transport {
    send_key: [u8; KEY_LEN],
    receive_key: [u8; KEY_LEN],
    send_nonce: u64,
    receive_nonce: u64,
    // Per-direction failure latches, like upstream's separate
    // CipherStates (`noise.ts:238–241,249–252`): a failed decrypt
    // ends only the receiving cipher, a failed encrypt only the
    // sending one.
    send_failed: bool,
    receive_failed: bool,
    /// Successful encrypts so far in this direction (== `send_nonce`).
    sent_messages: u64,
    /// Successful decrypts so far in this direction (== `receive_nonce`).
    received_messages: u64,
    /// Per-direction rekey interval (`link.ts:59` default).
    rekey_interval: u64,
}

/// Both transport directions' resumable state: each key and next nonce, plus
/// the engine's derived counters for wire snapshots/tests. Mirrors upstream
/// `Noise.TransportSnapshot` (`noise.ts:48–68`) with our counter bookkeeping
/// kept alongside. Keys are intentionally not rendered by `Debug`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TransportSnapshot {
    /// Outgoing CipherState key (32 bytes).
    pub send_key: [u8; KEY_LEN],
    /// Incoming CipherState key (32 bytes).
    pub receive_key: [u8; KEY_LEN],
    /// Nonce the next outgoing message will use.
    pub send_nonce: u64,
    /// Nonce the next incoming message must use.
    pub receive_nonce: u64,
    /// Successful encrypts so far at snapshot time (== `send_nonce`).
    pub sent_messages: u64,
    /// Successful decrypts so far at snapshot time (== `receive_nonce`).
    pub received_messages: u64,
    /// Per-direction rekey interval this transport was built with.
    pub rekey_interval: u64,
}

impl fmt::Debug for TransportSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportSnapshot")
            .field("send_nonce", &self.send_nonce)
            .field("receive_nonce", &self.receive_nonce)
            .field("sent_messages", &self.sent_messages)
            .field("received_messages", &self.received_messages)
            .field("rekey_interval", &self.rekey_interval)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transport(..)")
    }
}

#[allow(dead_code)]
impl Transport {
    fn new(
        send_key: [u8; KEY_LEN],
        receive_key: [u8; KEY_LEN],
        rekey_interval: u64,
        send_nonce: u64,
        receive_nonce: u64,
    ) -> Self {
        Self {
            send_key,
            receive_key,
            send_nonce,
            receive_nonce,
            send_failed: false,
            receive_failed: false,
            sent_messages: send_nonce,
            received_messages: receive_nonce,
            rekey_interval,
        }
    }

    /// Rebuild a transport from a snapshot, byte-for-byte
    /// (upstream `Noise.restoreTransport`, `noise.ts:211–221`):
    /// refuses a spent/reserved nonce (`BadNonce`), a zero rekey
    /// interval, or mismatched derived counters.
    ///
    /// # Errors
    /// [`MachineNoiseError::InvalidNonce`] for the reserved nonce
    /// `2^64 - 1`; [`MachineNoiseError::InvalidRekeyInterval`] for
    /// interval 0; [`MachineNoiseError::WrongStep`] when the
    /// snapshot's counters disagree with its nonces.
    pub fn restore(snapshot: TransportSnapshot) -> Result<Self, MachineNoiseError> {
        if snapshot.rekey_interval == 0 {
            return Err(MachineNoiseError::InvalidRekeyInterval { interval: 0 });
        }
        if snapshot.send_nonce >= RESERVED_NONCE {
            return Err(MachineNoiseError::InvalidNonce { nonce: snapshot.send_nonce });
        }
        if snapshot.receive_nonce >= RESERVED_NONCE {
            return Err(MachineNoiseError::InvalidNonce { nonce: snapshot.receive_nonce });
        }
        if snapshot.sent_messages != snapshot.send_nonce || snapshot.received_messages != snapshot.receive_nonce {
            return Err(MachineNoiseError::WrongStep);
        }
        Ok(Self::new(
            snapshot.send_key,
            snapshot.receive_key,
            snapshot.rekey_interval,
            snapshot.send_nonce,
            snapshot.receive_nonce,
        ))
    }

    /// Encrypt one transport message (§5.1 `CipherState` with empty
    /// AD, as upstream transport encryption `noise.ts:249–252`).
    /// On success the send counter advances and, when it reaches
    /// a multiple of the rekey interval, the sending cipher
    /// rekeys before the next message (`frames.ts:192–196`).
    ///
    /// # Errors
    /// [`MachineNoiseError::MessageTooLong`] if `plaintext` exceeds
    /// `MAX_MESSAGE_LEN − TAG_LEN` (not counted, cipher not
    /// ended); otherwise [`MachineNoiseError::Snow`] once the
    /// cipher has failed/spent.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, MachineNoiseError> {
        if self.send_failed {
            return Err(MachineNoiseError::WrongStep);
        }
        if plaintext.len() > MAX_MESSAGE_LEN - TAG_LEN {
            return Err(MachineNoiseError::MessageTooLong { len: plaintext.len() });
        }
        if self.send_nonce >= RESERVED_NONCE {
            self.send_failed = true;
            return Err(MachineNoiseError::WrongStep);
        }
        let out = match aes_gcm_encrypt(&self.send_key, self.send_nonce, plaintext) {
            Ok(out) => out,
            Err(()) => {
                self.send_failed = true;
                return Err(MachineNoiseError::Snow(snow::Error::Decrypt));
            }
        };
        self.send_nonce = self.send_nonce.wrapping_add(1);
        self.sent_messages = self.sent_messages.wrapping_add(1);
        if self.sent_messages % self.rekey_interval == 0 {
            aes_gcm_rekey(&mut self.send_key);
        }
        Ok(out)
    }

    /// Decrypt the next transport message, in order. Any failure
    /// ends this cipher, mirroring upstream (`noise.ts:238–241`).
    /// On success the receive counter advances and, at a multiple
    /// of the rekey interval, the receiving cipher rekeys before
    /// the next message (`frames.ts:198–203`) — the mirror of
    /// the sender's rekey after encrypting the same message.
    ///
    /// # Errors
    /// [`MachineNoiseError::Snow`] for a wrong-order, replayed,
    /// truncated or tampered ciphertext.
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, MachineNoiseError> {
        if self.receive_failed {
            return Err(MachineNoiseError::WrongStep);
        }
        if ciphertext.len() > MAX_MESSAGE_LEN {
            self.receive_failed = true;
            return Err(MachineNoiseError::Snow(snow::Error::Input));
        }
        if self.receive_nonce >= RESERVED_NONCE {
            self.receive_failed = true;
            return Err(MachineNoiseError::WrongStep);
        }
        let out = match aes_gcm_decrypt(&self.receive_key, self.receive_nonce, ciphertext) {
            Ok(out) => out,
            Err(()) => {
                self.receive_failed = true;
                return Err(MachineNoiseError::Snow(snow::Error::Decrypt));
            }
        };
        self.receive_nonce = self.receive_nonce.wrapping_add(1);
        self.received_messages = self.received_messages.wrapping_add(1);
        if self.received_messages % self.rekey_interval == 0 {
            aes_gcm_rekey(&mut self.receive_key);
        }
        Ok(out)
    }

    /// Successful encrypts in the sending direction (== send nonce).
    #[must_use]
    pub fn sent_messages(&self) -> u64 {
        self.sent_messages
    }

    /// Successful decrypts in the receiving direction (== receive nonce).
    #[must_use]
    pub fn received_messages(&self) -> u64 {
        self.received_messages
    }

    /// The per-direction rekey interval this transport was built with.
    #[must_use]
    pub fn rekey_interval(&self) -> u64 {
        self.rekey_interval
    }

    /// Rekey the sending cipher now (upstream `Noise.Transport`
    /// `send.rekey`, `noise.ts:42–45`): §4.2 default rotation,
    /// nonce kept, counters untouched. Automatic rekeying in
    /// `encrypt`/`decrypt` is what keeps both sides in step;
    /// calling this manually desynchronises the peer unless it
    /// rekeys the matching direction after the same message.
    pub fn rekey_outgoing(&mut self) {
        aes_gcm_rekey(&mut self.send_key);
    }

    /// Rekey the receiving cipher now; see [`Transport::rekey_outgoing`].
    pub fn rekey_incoming(&mut self) {
        aes_gcm_rekey(&mut self.receive_key);
    }

    /// Both directions' keys, nonces and counters as they stand.
    /// Upstream `Noise.Transport.snapshot` (`noise.ts:48–52`)
    /// fails `WrongStep` once either direction failed or a nonce
    /// reached the reserved maximum, so a restored transport never
    /// receives `BadNonce` (`machine-noise.test.ts:491`).
    ///
    /// # Errors
    /// [`MachineNoiseError::WrongStep`] once either direction has
    /// failed or its nonce is spent.
    pub fn snapshot(&self) -> Result<TransportSnapshot, MachineNoiseError> {
        if self.send_failed
            || self.receive_failed
            || self.send_nonce >= RESERVED_NONCE
            || self.receive_nonce >= RESERVED_NONCE
        {
            return Err(MachineNoiseError::WrongStep);
        }
        Ok(TransportSnapshot {
            send_key: self.send_key,
            receive_key: self.receive_key,
            send_nonce: self.send_nonce,
            receive_nonce: self.receive_nonce,
            sent_messages: self.sent_messages,
            received_messages: self.received_messages,
            rekey_interval: self.rekey_interval,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(text: &str) -> Vec<u8> {
        assert!(text.len() % 2 == 0, "odd hex length");
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("valid hex"))
            .collect()
    }

    fn hex_encode(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    fn fixed_handshake(initiator: bool, static_private: &[u8], prologue: &[u8], ephemeral: &[u8]) -> Handshake {
        Handshake {
            state: build_handshake(initiator, static_private, prologue, Some(ephemeral)).unwrap(),
            initiator,
            failed: false,
        }
    }

    /// RFC 8032 §7.1 TEST 1: seed → public key, and the empty-message
    /// signature. Independent of upstream (its own identity tests use
    /// random seeds), but pins the derivation upstream's PKCS8/SPKI
    /// wrapping performs.
    #[test]
    fn ed25519_rfc8032_known_answer() {
        let seed = hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let identity = Identity::from_seed(&seed).unwrap();
        assert_eq!(
            hex_encode(&identity.public_key()),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        assert_eq!(identity.seed(), seed.as_slice());
        assert_eq!(identity.home_b64url(), "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo");
        let signature = identity.sign(b"");
        assert_eq!(
            hex_encode(&signature),
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
        assert!(Identity::verify(&identity.public_key(), b"", &signature));
        assert!(!Identity::verify(&identity.public_key(), b"x", &signature));
        let mut tampered = signature;
        tampered[0] ^= 1;
        assert!(!Identity::verify(&identity.public_key(), b"", &tampered));
        // Malformed lengths are `false`, never a panic/error.
        assert!(!Identity::verify(&identity.public_key()[..31], b"", &signature));
        assert!(!Identity::verify(&identity.public_key(), b"", &signature[..63]));
        assert!(!Identity::verify(&[], b"", &[]));
    }

    #[test]
    fn identity_seed_length_is_typed() {
        for len in [0usize, 31, 33] {
            assert!(
                matches!(
                    Identity::from_seed(&vec![0u8; len]),
                    Err(MachineNoiseError::InvalidKeyLength {
                        field: "seed",
                        len: got,
                        expected: KEY_LEN,
                    }) if got == len
                ),
                "len {len}"
            );
        }
        // The array form is infallible and agrees with `from_seed`.
        let identity = Identity::from_seed_array([3u8; 32]);
        assert_eq!(identity.public_key(), Identity::from_seed(&[3u8; 32]).unwrap().public_key());
    }

    #[test]
    fn base64url_no_padding_shape() {
        assert_eq!(base64url_encode(&[0u8; 32]), "A".repeat(43));
        assert_eq!(base64url_encode(&[]), "");
        assert_eq!(base64url_encode(&[0xff]), "_w");
        assert_eq!(base64url_encode(&[0xff, 0xff]), "__8");
        assert_eq!(base64url_encode(&[0xff, 0xff, 0xff]), "____");
    }

    #[test]
    fn debug_never_shows_secrets() {
        let identity = Identity::from_seed_array([9u8; 32]);
        let rendered = format!("{identity:?}");
        assert!(rendered.starts_with("Identity(public_key="), "{rendered}");
        assert!(!rendered.contains(&hex_encode(&[9u8; 32])));
        let pair = X25519KeyPair {
            public_key: [1u8; 32],
            private_key: [2u8; 32],
        };
        let rendered = format!("{pair:?}");
        assert!(rendered.contains("private_key=<redacted>"), "{rendered}");
        assert!(!rendered.contains(&hex_encode(&[2u8; 32])));
    }

    struct Vector {
        prologue: &'static str,
        init_static: &'static str,
        init_ephemeral: &'static str,
        resp_static: &'static str,
        resp_ephemeral: &'static str,
        handshake_hash: Option<&'static str>,
        messages: &'static [(&'static str, &'static str)],
    }

    /// Both published `Noise_XX_25519_AESGCM_SHA256` vectors from
    /// snow's `tests/vectors/{cacophony,snow}.txt`, as copied into
    /// upstream's `noise-xx-vectors.json` fixture (`(payload,
    /// ciphertext)` hex pairs, handshake then transport messages).
    const VECTORS: &[Vector] = &[
        Vector {
            prologue: "4a6f686e2047616c74",
            init_static: "e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1",
            init_ephemeral: "893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a",
            resp_static: "4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893",
            resp_ephemeral: "bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b",
            handshake_hash: Some("1b7aefb1125762aa21a252890d00af54519638b76437444538f9a52f21e2e0dc"),
            messages: &[
                (
                    "4c756477696720766f6e204d69736573",
                    "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79444c756477696720766f6e204d69736573",
                ),
                (
                    "4d757272617920526f746862617264",
                    "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f144808843757117acceb05bd7a45733bc22015c97a9d0cbaf41b80446d5988ff5127235d76b79eade70f473d6a4ef521fdcbeda5340d01e028ba793fc059f2724a83af05f12dda0448a7621a926b379a92477fd",
                ),
                (
                    "462e20412e20486179656b",
                    "c90f1cf77eba4e50edb038991565e36c9758943a989229b6051244dc4fbecb6946744b401af2ee1a5881b65fbb87fd07cb6a328ececc9ce6ce84c399dc332d4fd521fa4bb7f467ce909395",
                ),
                ("4361726c204d656e676572", "bc3fa77f6aca3e8466d7dc6bea10013e88a6a29add5132b461806c"),
                (
                    "4a65616e2d426170746973746520536179",
                    "250b01074cdfe0df2ecf8ccbf1737b15a2ddb5b52fd9a396604e9c793cee3b3bb9",
                ),
                (
                    "457567656e2042f6686d20766f6e2042617765726b",
                    "449d4d433b3cdc3d02bf6fc881774b9df54366ebcffb9689bb13f14709822cd7ef42bcdb4d",
                ),
            ],
        },
        Vector {
            prologue: "5468657265206973206e6f20726967687420616e642077726f6e672e2054686572652773206f6e6c792066756e20616e6420626f72696e672e",
            init_static: "67a147237ca2e511a5328abf44fc049e725d23ac193f1d5e8da60d543670cd39",
            init_ephemeral: "b4dbfea92d1afb2ce4a508bd5e014d21ee95ced8d12346d226985d40b2da95e7",
            resp_static: "0e64a9143ba4c2bb79a25cd1c12575a9da949b52338b32fe1208e4b598c9acc0",
            resp_ephemeral: "c3142e465cafd8356330d7f910146c5428a524e723df165d76a2d5a697aa7e6d",
            handshake_hash: None,
            messages: &[
                (
                    "09f6721fa79e976f05d523c07e4818bfad6903108a05734e3163cec30442fcf5",
                    "c8a324f41408be37f760130b5a8f2c4e9c92bab229e9b78007aa43b7c7656b3409f6721fa79e976f05d523c07e4818bfad6903108a05734e3163cec30442fcf5",
                ),
                (
                    "af62581a26fc31c4b722c1f04d73d845eb6daf35bcd64fc805a46a74bd747d90",
                    "4e935a4c1dccaf91b78062590be1e790f984eeff2ab9a219e491387a99dbfe53b9ea4a0a1b78a30056a0615ef4cfcc5d5bcfa087abd07df701c08b2410ab385c490a43cd853a15a1d1e8162c25b78d362ff84afd1f02e0d0e8d25ada33fe5f8e8856cc49e9a896c1c10616508f52387ca29d35a037c7d1c968a45d07daf01667",
                ),
                (
                    "bae081c11b0a050d08a48d4a2dd387bd927e18d12c1f2758ae712ec4e3948dc8",
                    "72eb5f83ef7773b38886a657b2216368f76f51e90855aaec0c9cd65c7750c531b3ef8a9261065b9b73009e698c3e0e1e7153c64e842d877db5f0953c2a43f12bdee99b360ebc11ee64a2989bf8f486a45267753caf35ad5900224e9b04c4b5b2",
                ),
                (
                    "062b027afab93baa74c7cdc1ac71b3486636bed142caec9f70f4dd672dbe120d",
                    "9953df9aa4294b12364dd6896de6e705564a5583c67ed86f0b985054d63f4381bdb99faa8633893643d6ee3ba987344f",
                ),
                (
                    "3000ff396f68e4d00ac10c97a4c14e5901e3245dc29f9a801427babd59bfc2a3",
                    "d9ea28203c96f5ac9024541d8f05e5e9bbfedccf701d2a2130ddeada49446a546d03c3ed440558782120b95e537a229e",
                ),
            ],
        },
    ];

    #[test]
    fn published_noise_xx_vectors_known_answer() {
        // Full wire-byte equality against the fixture, mirroring
        // upstream machine-noise.test.ts:48-94 step for step.
        for vector in VECTORS {
            let prologue = hex_decode(vector.prologue);
            let mut initiator = fixed_handshake(true, &hex_decode(vector.init_static), &prologue, &hex_decode(vector.init_ephemeral));
            let mut responder = fixed_handshake(
                false,
                &hex_decode(vector.resp_static),
                &prologue,
                &hex_decode(vector.resp_ephemeral),
            );
            for (index, (payload, ciphertext)) in vector.messages[..3].iter().enumerate() {
                let payload = hex_decode(payload);
                let expected = hex_decode(ciphertext);
                let (sender, receiver) = if index % 2 == 0 {
                    (&mut initiator, &mut responder)
                } else {
                    (&mut responder, &mut initiator)
                };
                let message = sender.write_message(&payload).unwrap();
                assert_eq!(message, expected, "handshake message {index} wire bytes");
                assert_eq!(
                    receiver.read_message(&expected).unwrap(),
                    payload,
                    "handshake message {index} payload"
                );
            }
            if let Some(expected) = vector.handshake_hash {
                assert_eq!(hex_encode(&initiator.handshake_hash()), expected);
            }
            assert!(initiator.remote_static().is_some() && responder.remote_static().is_some());
            let mut initiator_transport = initiator.into_transport().unwrap();
            let mut responder_transport = responder.into_transport().unwrap();
            for (index, (payload, ciphertext)) in vector.messages[3..].iter().enumerate() {
                let payload = hex_decode(payload);
                let expected = hex_decode(ciphertext);
                // Transport message 0 is the responder's (overall
                // message 4), then they alternate.
                let (sender, receiver) = if index % 2 == 0 {
                    (&mut responder_transport, &mut initiator_transport)
                } else {
                    (&mut initiator_transport, &mut responder_transport)
                };
                assert_eq!(sender.encrypt(&payload).unwrap(), expected, "transport message {index} wire bytes");
                assert_eq!(receiver.decrypt(&expected).unwrap(), payload, "transport message {index} payload");
            }
        }
    }

    #[test]
    fn fresh_handshake_roundtrip_both_directions() {
        // Upstream `complete()` payloads ("one"/"two"/"three"),
        // machine-noise.test.ts:31–39, over the link prologue.
        let initiator_keys = generate_key_pair().unwrap();
        let responder_keys = generate_key_pair().unwrap();
        let mut initiator = Handshake::new_initiator(&initiator_keys.private_key).unwrap();
        let mut responder = Handshake::new_responder(&responder_keys.private_key).unwrap();
        assert_eq!(initiator.remote_static(), None);
        assert_eq!(responder.remote_static(), None);
        assert_eq!(initiator.handshake_hash(), responder.handshake_hash());

        let first = initiator.write_message(b"one").unwrap();
        let hash_after_first = initiator.handshake_hash();
        assert_eq!(responder.read_message(&first).unwrap(), b"one");
        assert_eq!(responder.handshake_hash(), hash_after_first);

        let second = responder.write_message(b"two").unwrap();
        assert_eq!(initiator.read_message(&second).unwrap(), b"two");
        assert_eq!(initiator.handshake_hash(), responder.handshake_hash());
        assert_eq!(initiator.remote_static(), Some(responder_keys.public_key));

        let third = initiator.write_message(b"three").unwrap();
        assert_eq!(responder.read_message(&third).unwrap(), b"three");
        assert_eq!(responder.remote_static(), Some(initiator_keys.public_key));
        assert!(initiator.is_finished() && responder.is_finished());

        let mut initiator_transport = initiator.into_transport().unwrap();
        let mut responder_transport = responder.into_transport().unwrap();
        for round in 0..3 {
            let up = format!("up {round}");
            let sealed = initiator_transport.encrypt(up.as_bytes()).unwrap();
            assert_eq!(responder_transport.decrypt(&sealed).unwrap(), up.as_bytes());
            let down = format!("down {round}");
            let sealed = responder_transport.encrypt(down.as_bytes()).unwrap();
            assert_eq!(initiator_transport.decrypt(&sealed).unwrap(), down.as_bytes());
        }
        let sealed = initiator_transport.encrypt(b"").unwrap();
        assert_eq!(responder_transport.decrypt(&sealed).unwrap(), b"");
    }

    #[test]
    fn upstream_link_message_lengths_with_proof_sized_payloads() {
        // Message 2/3 payloads sized exactly like the link proofs
        // (96 and 129 bytes) must produce the wired 192/193-byte
        // carrier messages upstream receives (`link.ts:54–56,492,496`).
        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::new_responder(&[2u8; 32]).unwrap();
        let first = initiator.write_message(b"").unwrap();
        assert_eq!(first.len(), LINK_FIRST_LEN);
        responder.read_message(&first).unwrap();
        let second = responder.write_message(&[0u8; KEY_LEN + SIGNATURE_LEN]).unwrap();
        assert_eq!(second.len(), LINK_SECOND_LEN);
        initiator.read_message(&second).unwrap();
        let mut third_payload = vec![0u8; KEY_LEN + SIGNATURE_LEN + 1 + KEY_LEN];
        third_payload[KEY_LEN + SIGNATURE_LEN] = 1;
        let third = initiator.write_message(&third_payload).unwrap();
        assert_eq!(third.len(), LINK_THIRD_LEN);
        assert_eq!(responder.read_message(&third).unwrap(), third_payload);
    }

    #[test]
    fn tampered_handshake_and_transport_fail() {
        // Flip one bit in message 2: the initiator must refuse it
        // (this is where the prologue/ephemeral binding is checked).
        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::new_responder(&[2u8; 32]).unwrap();
        let first = initiator.write_message(b"one").unwrap();
        responder.read_message(&first).unwrap();
        let mut second = responder.write_message(b"two").unwrap();
        second[10] ^= 1;
        assert!(initiator.read_message(&second).is_err());
        assert_eq!(initiator.remote_static(), None);
        assert!(matches!(initiator.write_message(b"x"), Err(MachineNoiseError::WrongStep)));

        // Flip one bit in a transport message: decrypt fails, and
        // the receiver cipher is ended (a valid copy then fails too,
        // the ordered-link rule of `noise.ts:150–152`).
        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::new_responder(&[2u8; 32]).unwrap();
        complete(&mut initiator, &mut responder);
        let mut initiator_transport = initiator.into_transport().unwrap();
        let mut responder_transport = responder.into_transport().unwrap();
        let sealed = initiator_transport.encrypt(b"hello").unwrap();
        let mut forged = sealed.clone();
        forged[0] ^= 1;
        assert!(responder_transport.decrypt(&forged).is_err());
        // The receiving cipher is latched ended (snow alone would
        // still accept the valid copy, since its nonce did not
        // advance on the failed decrypt).
        assert!(matches!(responder_transport.decrypt(&sealed), Err(MachineNoiseError::WrongStep)));
    }

    #[test]
    fn wrong_prologue_fails_at_message_two() {
        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::responder_with_prologue(&[2u8; 32], b"not-opencode-link-v1").unwrap();
        let first = initiator.write_message(b"one").unwrap();
        // Message 1 is not authenticated yet, so this read succeeds;
        // the mismatch surfaces when the initiator binds message 2.
        responder.read_message(&first).unwrap();
        let second = responder.write_message(b"two").unwrap();
        assert!(initiator.read_message(&second).is_err());
    }

    #[test]
    fn replayed_transport_message_fails() {
        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::new_responder(&[2u8; 32]).unwrap();
        complete(&mut initiator, &mut responder);
        let mut initiator_transport = initiator.into_transport().unwrap();
        let mut responder_transport = responder.into_transport().unwrap();
        let sealed = initiator_transport.encrypt(b"once").unwrap();
        assert_eq!(responder_transport.decrypt(&sealed).unwrap(), b"once");
        assert!(responder_transport.decrypt(&sealed).is_err());
    }

    #[test]
    fn length_validation_is_typed() {
        assert!(matches!(
            Handshake::new_initiator(&[0u8; 31]),
            Err(MachineNoiseError::InvalidKeyLength {
                field: "static_private_key",
                len: 31,
                expected: KEY_LEN,
            })
        ));
        assert!(matches!(
            Handshake::new_responder(&[0u8; 33]),
            Err(MachineNoiseError::InvalidKeyLength {
                field: "static_private_key",
                len: 33,
                expected: KEY_LEN,
            })
        ));

        let mut initiator = Handshake::new_initiator(&[1u8; 32]).unwrap();
        let mut responder = Handshake::new_responder(&[2u8; 32]).unwrap();
        complete(&mut initiator, &mut responder);
        let mut transport = initiator.into_transport().unwrap();
        let too_long = vec![0u8; MAX_MESSAGE_LEN - TAG_LEN + 1];
        assert!(matches!(
            transport.encrypt(&too_long),
            Err(MachineNoiseError::MessageTooLong { len }) if len == too_long.len()
        ));
        assert!(matches!(
            transport.encrypt(&vec![0u8; MAX_MESSAGE_LEN + 1]),
            Err(MachineNoiseError::MessageTooLong { .. })
        ));
    }

    /// A completed fixed-key pair split into transports with the
    /// given rekey interval (deterministic statics+ephemerals, so
    /// two pairs built identically produce identical wire bytes).
    fn transport_pair(interval: u64) -> (Transport, Transport) {
        let prologue = b"opencode-link-v1";
        let mut initiator = fixed_handshake(
            true,
            &hex_decode("1111111111111111111111111111111111111111111111111111111111111111"),
            prologue,
            &hex_decode("2222222222222222222222222222222222222222222222222222222222222222"),
        );
        let mut responder = fixed_handshake(
            false,
            &hex_decode("3333333333333333333333333333333333333333333333333333333333333333"),
            prologue,
            &hex_decode("4444444444444444444444444444444444444444444444444444444444444444"),
        );
        complete(&mut initiator, &mut responder);
        (
            initiator.into_transport_with_rekey_interval(interval).unwrap(),
            responder.into_transport_with_rekey_interval(interval).unwrap(),
        )
    }

    #[test]
    fn rekey_interval_constant_and_zero_rejected() {
        // Upstream `REKEY_INTERVAL = 2 ** 20` (`link.ts:59`).
        assert_eq!(REKEY_INTERVAL, 1 << 20);
        assert_eq!(RESERVED_NONCE, u64::MAX);
        let mut initiator = fixed_handshake(true, &[1u8; 32], b"opencode-link-v1", &[2u8; 32]);
        let mut responder = fixed_handshake(false, &[3u8; 32], b"opencode-link-v1", &[4u8; 32]);
        complete(&mut initiator, &mut responder);
        assert!(matches!(
            initiator.into_transport_with_rekey_interval(0),
            Err(MachineNoiseError::InvalidRekeyInterval { interval: 0 })
        ));
        let transport = responder.into_transport().unwrap();
        assert_eq!(transport.rekey_interval(), REKEY_INTERVAL);
        assert_eq!(transport.sent_messages(), 0);
        assert_eq!(transport.received_messages(), 0);
    }

    #[test]
    fn rekey_roundtrip_both_directions_after_threshold() {
        // Interval 3: messages 1..=3 ride the initial keys, #3's
        // success rekeys, #4..=6 the next keys, #7 the third —
        // in each direction independently, counters==nonces.
        let (mut initiator, mut responder) = transport_pair(3);
        for round in 0..7u64 {
            let up = format!("up {round}");
            let sealed = initiator.encrypt(up.as_bytes()).unwrap();
            assert_eq!(responder.decrypt(&sealed).unwrap(), up.as_bytes(), "up {round}");
            let down = format!("down {round}");
            let sealed = responder.encrypt(down.as_bytes()).unwrap();
            assert_eq!(initiator.decrypt(&sealed).unwrap(), down.as_bytes(), "down {round}");
        }
        assert_eq!(initiator.sent_messages(), 7);
        assert_eq!(initiator.received_messages(), 7);
        assert_eq!(responder.sent_messages(), 7);
        assert_eq!(responder.received_messages(), 7);
        let snap = initiator.snapshot().unwrap();
        assert_eq!(snap.send_nonce, 7);
        assert_eq!(snap.receive_nonce, 7);
        assert_eq!(snap.rekey_interval, 3);
        // Resume seeding: only the count since the last rekey matters.
        assert_eq!(count_since_rekey(snap.send_nonce, snap.rekey_interval), 1);
    }

    #[test]
    fn rekey_changes_wire_bytes_exactly_at_interval() {
        // Same fixed handshake, one pair rekeying at 3, one
        // effectively never: identical through message 3, then
        // diverged — and each pair still decrypts its own wire.
        let (mut fast_send, mut fast_recv) = transport_pair(3);
        let (mut slow_send, mut slow_recv) = transport_pair(1_000_000);
        for index in 0..7 {
            let payload = format!("m{index}");
            let fast = fast_send.encrypt(payload.as_bytes()).unwrap();
            let slow = slow_send.encrypt(payload.as_bytes()).unwrap();
            if index < 3 {
                assert_eq!(fast, slow, "message {index} precedes the rekey");
            } else {
                assert_ne!(fast, slow, "message {index} follows the rekey");
            }
            assert_eq!(fast_recv.decrypt(&fast).unwrap(), payload.as_bytes());
            assert_eq!(slow_recv.decrypt(&slow).unwrap(), payload.as_bytes());
        }
    }

    #[test]
    fn restored_transport_carries_on_byte_for_byte_before_and_after_rekey() {
        // Upstream machine-noise.test.ts:429-467: a restored copy
        // agrees byte-for-byte at the same nonce, across the automatic
        // rekey and across a manual rekey (new key, nonce kept).
        let (mut initiator, mut responder) = transport_pair(3);
        let mut restored = Transport::restore(initiator.snapshot().unwrap()).unwrap();
        for index in 0..4 {
            let payload = format!("m{index}");
            let up = initiator.encrypt(payload.as_bytes()).unwrap();
            assert_eq!(
                restored.encrypt(payload.as_bytes()).unwrap(),
                up,
                "same key/nonce wire bytes at message {index}"
            );
            assert_eq!(responder.decrypt(&up).unwrap(), payload.as_bytes());
            let down = responder.encrypt(payload.as_bytes()).unwrap();
            assert_eq!(initiator.decrypt(&down).unwrap(), payload.as_bytes());
            assert_eq!(restored.decrypt(&down).unwrap(), payload.as_bytes());
            assert_eq!(initiator.snapshot().unwrap(), restored.snapshot().unwrap());
        }
        initiator.rekey_outgoing();
        responder.rekey_incoming();
        let after = initiator.snapshot().unwrap();
        let mut again = Transport::restore(after).unwrap();
        let sealed = again.encrypt(b"after rekey").unwrap();
        assert_eq!(responder.decrypt(&sealed).unwrap(), b"after rekey");
        assert_eq!(again.snapshot().unwrap().send_key, initiator.snapshot().unwrap().send_key);
    }

    #[test]
    fn restore_refuses_spent_nonce_and_spent_snapshot_is_wrong_step() {
        // Upstream machine-noise.test.ts:469-491: a snapshot carrying
        // the reserved nonce is BadNonce; a transport that reaches the
        // nonce refuses to snapshot rather than emit one.
        let (mut initiator, _) = transport_pair(1_000_000);
        let mut snap = initiator.snapshot().unwrap();
        snap.send_nonce = RESERVED_NONCE;
        assert!(matches!(
            Transport::restore(snap),
            Err(MachineNoiseError::InvalidNonce { nonce }) if nonce == RESERVED_NONCE
        ));
        let mut snap = initiator.snapshot().unwrap();
        snap.receive_nonce = RESERVED_NONCE;
        assert!(matches!(
            Transport::restore(snap),
            Err(MachineNoiseError::InvalidNonce { nonce }) if nonce == RESERVED_NONCE
        ));
        let mut snap = initiator.snapshot().unwrap();
        snap.send_nonce = RESERVED_NONCE - 1;
        snap.sent_messages = RESERVED_NONCE - 1;
        let mut near = Transport::restore(snap).unwrap();
        assert!(near.encrypt(b"last").is_ok());
        assert!(matches!(near.snapshot(), Err(MachineNoiseError::WrongStep)));
        assert!(matches!(near.encrypt(b"over"), Err(MachineNoiseError::WrongStep)));

        let (mut sender, mut receiver) = transport_pair(1_000_000);
        let sealed = sender.encrypt(b"x").unwrap();
        let mut forged = sealed.clone();
        forged[0] ^= 1;
        assert!(receiver.decrypt(&forged).is_err());
        assert!(matches!(receiver.snapshot(), Err(MachineNoiseError::WrongStep)));
    }

    #[test]
    fn counter_threshold_and_failed_ops_do_not_count() {
        let (mut initiator, mut responder) = transport_pair(2);
        // A too-long encrypt is refused before counting/rekeying.
        assert!(matches!(
            initiator.encrypt(&vec![0u8; MAX_MESSAGE_LEN - TAG_LEN + 1]),
            Err(MachineNoiseError::MessageTooLong { .. })
        ));
        assert_eq!(initiator.sent_messages(), 0);
        let first = initiator.encrypt(b"a").unwrap();
        assert_eq!(responder.decrypt(&first).unwrap(), b"a");
        assert_eq!(initiator.sent_messages(), 1);
        let second = initiator.encrypt(b"b").unwrap();
        // Counter hit the interval at #2: sender already rekeyed,
        // receiver rekeys on decrypting #2; #3 rides the new key.
        assert_eq!(responder.decrypt(&second).unwrap(), b"b");
        let third = initiator.encrypt(b"c").unwrap();
        assert_eq!(responder.decrypt(&third).unwrap(), b"c");
        assert_eq!(initiator.sent_messages(), 3);
        assert_eq!(responder.received_messages(), 3);
    }

    #[test]
    fn manual_rekey_roundtrip_and_unsynced_peer_fails() {
        let (mut initiator, mut responder) = transport_pair(1_000_000);
        let sealed = initiator.encrypt(b"before").unwrap();
        assert_eq!(responder.decrypt(&sealed).unwrap(), b"before");
        // Both sides rotate the initiator->responder direction.
        initiator.rekey_outgoing();
        responder.rekey_incoming();
        let sealed = initiator.encrypt(b"after").unwrap();
        assert_eq!(responder.decrypt(&sealed).unwrap(), b"after");

        // Sender-only rotation: the peer's next decrypt fails and
        // its receiving cipher ends; snapshot is then WrongStep.
        let (mut initiator, mut responder) = transport_pair(1_000_000);
        initiator.rekey_outgoing();
        let sealed = initiator.encrypt(b"x").unwrap();
        assert!(responder.decrypt(&sealed).is_err());
        assert!(matches!(responder.snapshot(), Err(MachineNoiseError::WrongStep)));
        assert!(matches!(responder.decrypt(&sealed), Err(MachineNoiseError::WrongStep)));
    }

    #[test]
    fn count_since_rekey_resume_seeding() {
        // `nonce % interval` (`link.ts:411-414`), exact at any size.
        assert_eq!(count_since_rekey(0, REKEY_INTERVAL), 0);
        assert_eq!(count_since_rekey(REKEY_INTERVAL - 1, REKEY_INTERVAL), REKEY_INTERVAL - 1);
        assert_eq!(count_since_rekey(REKEY_INTERVAL, REKEY_INTERVAL), 0);
        assert_eq!(count_since_rekey(REKEY_INTERVAL + 5, REKEY_INTERVAL), 5);
        assert_eq!(count_since_rekey(3 * REKEY_INTERVAL + 7, REKEY_INTERVAL), 7);
    }

    fn complete(initiator: &mut Handshake, responder: &mut Handshake) {
        let first = initiator.write_message(b"one").unwrap();
        assert_eq!(responder.read_message(&first).unwrap(), b"one");
        let second = responder.write_message(b"two").unwrap();
        assert_eq!(initiator.read_message(&second).unwrap(), b"two");
        let third = initiator.write_message(b"three").unwrap();
        assert_eq!(responder.read_message(&third).unwrap(), b"three");
    }
}
