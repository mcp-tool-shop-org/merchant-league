//! Local `.league/` Ed25519 session key store for `league-tui` diplomatic whispers.
//!
//! Secret key bytes live strictly inside this module, are zeroized on drop, are never printed in
//! `Debug` or logs, and are never returned to UI/seat layers.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use league_seat_types::TableId;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::error::RelayError;
use crate::whisper_relay::{
    SignedWhisperEnvelope, UnsignedWhisperEnvelope, ed25519_pubkey_hex_from_secret,
    sign_whisper_envelope,
};

/// Schema version tag written into `.league/*.ed25519.json` key files.
pub const KEYSTORE_SCHEMA_VERSION: &str = "ml.keystore.v1";

/// Directory name created under the TUI save root and listed in `.gitignore`.
pub const LEAGUE_KEYSTORE_DIR_NAME: &str = ".league";

struct SeatSigningKey {
    secret: [u8; 32],
    pubkey_hex: String,
}

impl Drop for SeatSigningKey {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl fmt::Debug for SeatSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SeatSigningKey(<redacted>)")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyStoreDiskRecord {
    version: String,
    table_id: u64,
    seat: u8,
    ed25519_pubkey_hex: String,
    ed25519_secret_hex: String,
}

impl Drop for KeyStoreDiskRecord {
    fn drop(&mut self) {
        self.ed25519_secret_hex.zeroize();
    }
}

/// Manages git-ignored `.league/` Ed25519 session keypairs for local seats.
pub struct LocalKeyStore {
    dir: PathBuf,
    keys: BTreeMap<(u64, u8), SeatSigningKey>,
}

impl fmt::Debug for LocalKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalKeyStore(<redacted>)")
    }
}

impl LocalKeyStore {
    /// Resolves the canonical `.league/` directory path under `base_dir` without creating or
    /// modifying directories on disk.
    #[must_use]
    pub fn resolve_dir(base_dir: &Path) -> PathBuf {
        if base_dir.file_name().and_then(|n| n.to_str()) == Some(LEAGUE_KEYSTORE_DIR_NAME) {
            base_dir.to_path_buf()
        } else {
            base_dir.join(LEAGUE_KEYSTORE_DIR_NAME)
        }
    }

    /// Opens or creates `<base_dir>/.league/` (`0o700` on Unix) without creating any key file yet.
    pub fn open(base_dir: &Path) -> Result<Self, RelayError> {
        let dir = Self::resolve_dir(base_dir);
        fs::create_dir_all(&dir).map_err(|e| {
            RelayError::Io(format!(
                "failed to create local keystore directory {}: {e}",
                dir.display()
            ))
        })?;
        restrict_dir_permissions(&dir)?;
        Ok(Self {
            dir,
            keys: BTreeMap::new(),
        })
    }

    /// Returns the `.league/` directory path managed by this store.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Canonical key file path for `(table_id, seat)`.
    #[must_use]
    pub fn key_file_path(&self, table_id: TableId, seat: u8) -> PathBuf {
        self.dir
            .join(format!("table-{}-seat-{seat}.ed25519.json", table_id.0))
    }

    /// Loads an existing keypair from `.league/` or generates a fresh CSPRNG keypair (`0o600`),
    /// returning strictly the 64-hex Ed25519 verifying key (never secret bytes).
    pub fn ensure_seat_key(&mut self, table_id: TableId, seat: u8) -> Result<String, RelayError> {
        let cache_key = (table_id.0, seat);
        if let Some(existing) = self.keys.get(&cache_key) {
            return Ok(existing.pubkey_hex.clone());
        }

        let _lock = KeyStoreLockGuard::acquire(&self.dir)?;
        let path = self.key_file_path(table_id, seat);
        let key = match fs::symlink_metadata(&path) {
            Ok(_) => load_and_verify_key_file(&path, table_id, seat)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut secret = generate_nonzero_secret()?;
                let pubkey_hex = ed25519_pubkey_hex_from_secret(&secret);
                match write_key_file_atomic(&path, table_id, seat, &pubkey_hex, &secret) {
                    Ok(WriteKeyOutcome::Created) => SeatSigningKey { secret, pubkey_hex },
                    Ok(WriteKeyOutcome::AlreadyExists) => {
                        secret.zeroize();
                        load_and_verify_key_file(&path, table_id, seat)?
                    }
                    Err(write_err) => {
                        secret.zeroize();
                        return Err(write_err);
                    }
                }
            }
            Err(err) => {
                return Err(RelayError::Io(format!(
                    "failed inspecting keystore file {}: {err}",
                    path.display()
                )));
            }
        };
        let pubkey_hex = key.pubkey_hex.clone();
        self.keys.insert(cache_key, key);
        Ok(pubkey_hex)
    }

    /// Ensures the sender seat's keypair is loaded and signs `unsigned` without exposing secret
    /// key material to the caller.
    pub fn sign_whisper(
        &mut self,
        unsigned: &UnsignedWhisperEnvelope,
    ) -> Result<SignedWhisperEnvelope, RelayError> {
        let _ = self.ensure_seat_key(unsigned.table_id, unsigned.sender_seat)?;
        let Some(key) = self.keys.get(&(unsigned.table_id.0, unsigned.sender_seat)) else {
            return Err(RelayError::SeatConfig(
                "local Ed25519 seat key missing after ensure_seat_key".to_owned(),
            ));
        };
        sign_whisper_envelope(unsigned, &key.secret)
    }

    /// Ensures `(table_id, seat)`'s local `.league/` Ed25519 keypair is loaded and signs
    /// `domain_tag || payload`, returning the 128-hex Ed25519 signature without exposing secret bytes.
    pub fn sign_domain_bytes(
        &mut self,
        table_id: TableId,
        seat: u8,
        domain_tag: &[u8],
        payload: &[u8],
    ) -> Result<String, RelayError> {
        let _ = self.ensure_seat_key(table_id, seat)?;
        let Some(key) = self.keys.get(&(table_id.0, seat)) else {
            return Err(RelayError::SeatConfig(
                "local Ed25519 seat key missing after ensure_seat_key".to_owned(),
            ));
        };
        use ed25519_dalek::{Signer, SigningKey};
        let mut preimage = Vec::with_capacity(domain_tag.len() + payload.len());
        preimage.extend_from_slice(domain_tag);
        preimage.extend_from_slice(payload);
        let signing_key = SigningKey::from_bytes(&key.secret);
        let sig = signing_key.sign(&preimage);
        Ok(hex::encode(sig.to_bytes()))
    }
}

/// Strictly verifies a 128-hex Ed25519 signature produced by [`LocalKeyStore::sign_domain_bytes`]
/// against `pubkey_hex` (64 ASCII hex chars) over `domain_tag || payload`.
pub fn verify_ed25519_domain_signature(
    pubkey_hex: &str,
    domain_tag: &[u8],
    payload: &[u8],
    signature_hex: &str,
) -> Result<(), RelayError> {
    if pubkey_hex.len() != 64 || !pubkey_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RelayError::SeatConfig(
            "Ed25519 verifying key must be 64 ASCII hex characters".to_owned(),
        ));
    }
    if signature_hex.len() != 128 || !signature_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RelayError::SeatConfig(
            "Ed25519 signature must be 128 ASCII hex characters".to_owned(),
        ));
    }
    let pub_vec = hex::decode(pubkey_hex)
        .map_err(|_| RelayError::SeatConfig("invalid Ed25519 verifying key hex".to_owned()))?;
    let pub_bytes: [u8; 32] = pub_vec
        .try_into()
        .map_err(|_| RelayError::SeatConfig("Ed25519 verifying key must be 32 bytes".to_owned()))?;
    let sig_vec = hex::decode(signature_hex)
        .map_err(|_| RelayError::SeatConfig("invalid Ed25519 signature hex".to_owned()))?;
    let sig_bytes: [u8; 64] = sig_vec
        .try_into()
        .map_err(|_| RelayError::SeatConfig("Ed25519 signature must be 64 bytes".to_owned()))?;
    let mut preimage = Vec::with_capacity(domain_tag.len() + payload.len());
    preimage.extend_from_slice(domain_tag);
    preimage.extend_from_slice(payload);
    use ed25519_dalek::{Signature, VerifyingKey};
    let vk = VerifyingKey::from_bytes(&pub_bytes)
        .map_err(|_| RelayError::SeatConfig("invalid Ed25519 verifying key point".to_owned()))?;
    let sig = Signature::from_bytes(&sig_bytes);
    vk.verify_strict(&preimage, &sig)
        .map_err(|_| RelayError::SeatConfig("Ed25519 signature verification failed".to_owned()))
}

fn generate_nonzero_secret() -> Result<[u8; 32], RelayError> {
    let mut secret = [0u8; 32];
    for _ in 0..8 {
        getrandom::fill(&mut secret).map_err(|e| {
            RelayError::Io(format!("OS CSPRNG failed generating seat whisper key: {e}"))
        })?;
        if secret != [0u8; 32] {
            return Ok(secret);
        }
    }
    Err(RelayError::Io(
        "OS CSPRNG returned degenerate zero seed for seat whisper key".to_owned(),
    ))
}

fn load_and_verify_key_file(
    path: &Path,
    table_id: TableId,
    seat: u8,
) -> Result<SeatSigningKey, RelayError> {
    let raw = fs::read_to_string(path).map_err(|e| {
        RelayError::Io(format!(
            "failed to read keystore file {}: {e}",
            path.display()
        ))
    })?;
    let mut record: KeyStoreDiskRecord = serde_json::from_str(&raw).map_err(|e| {
        RelayError::CorruptLog(format!(
            "malformed keystore JSON in {}: {e}",
            path.display()
        ))
    })?;
    let mut raw_owned = raw;
    raw_owned.zeroize();

    if record.version != KEYSTORE_SCHEMA_VERSION
        || record.table_id != table_id.0
        || record.seat != seat
    {
        return Err(RelayError::CorruptLog(format!(
            "keystore metadata mismatch in {} for table {} seat {}",
            path.display(),
            table_id.0,
            seat
        )));
    }
    let decoded = hex::decode(record.ed25519_secret_hex.trim()).map_err(|_| {
        RelayError::CorruptLog(format!("invalid hex seed in keystore {}", path.display()))
    })?;
    let secret: [u8; 32] = decoded.try_into().map_err(|_| {
        RelayError::CorruptLog(format!(
            "invalid seed byte length in keystore {}",
            path.display()
        ))
    })?;
    if secret == [0u8; 32] {
        return Err(RelayError::CorruptLog(format!(
            "degenerate all-zero seed rejected in keystore {}",
            path.display()
        )));
    }
    let derived_pub = ed25519_pubkey_hex_from_secret(&secret);
    if !derived_pub.eq_ignore_ascii_case(record.ed25519_pubkey_hex.trim()) {
        return Err(RelayError::CorruptLog(format!(
            "pubkey mismatch against stored secret in keystore {}",
            path.display()
        )));
    }
    record.ed25519_secret_hex.zeroize();
    Ok(SeatSigningKey {
        secret,
        pubkey_hex: derived_pub,
    })
}

const KEYSTORE_LOCK_FILENAME: &str = ".keystore.lock";
const KEYSTORE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
static KEYSTORE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct KeyStoreLockGuard {
    file: fs::File,
}

impl KeyStoreLockGuard {
    fn acquire(dir: &Path) -> Result<Self, RelayError> {
        let lock_path = dir.join(KEYSTORE_LOCK_FILENAME);
        let file = open_restricted_lock_file(&lock_path).map_err(|e| {
            RelayError::Io(format!(
                "failed to open keystore lock {}: {e}",
                lock_path.display()
            ))
        })?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(TryLockError::WouldBlock) => {
                    if start.elapsed() >= KEYSTORE_LOCK_TIMEOUT {
                        return Err(RelayError::Io(format!(
                            "timed out waiting for keystore lock {}",
                            lock_path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(RelayError::Io(format!(
                        "failed locking keystore {}: {e}",
                        lock_path.display()
                    )));
                }
            }
        }
    }
}

impl Drop for KeyStoreLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKeyOutcome {
    Created,
    AlreadyExists,
}

fn write_key_file_atomic(
    target: &Path,
    table_id: TableId,
    seat: u8,
    pubkey_hex: &str,
    secret: &[u8; 32],
) -> Result<WriteKeyOutcome, RelayError> {
    let secret_hex = hex::encode(secret);
    let record = KeyStoreDiskRecord {
        version: KEYSTORE_SCHEMA_VERSION.to_owned(),
        table_id: table_id.0,
        seat,
        ed25519_pubkey_hex: pubkey_hex.to_owned(),
        ed25519_secret_hex: secret_hex,
    };
    let mut json = serde_json::to_string_pretty(&record)
        .map_err(|e| RelayError::Io(format!("failed to serialize local keystore record: {e}")))?;
    json.push('\n');

    let parent = target
        .parent()
        .ok_or_else(|| RelayError::Io("keystore target path has no parent directory".to_owned()))?;

    let mut opened_tmp: Option<(PathBuf, fs::File)> = None;
    for _ in 0..64 {
        let seq = KEYSTORE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".tmp-table-{}-seat-{}-{}-{seq}.ed25519.json",
            table_id.0,
            seat,
            std::process::id(),
        );
        let candidate = parent.join(tmp_name);
        match create_restricted_temp_file(&candidate) {
            Ok(file) => {
                opened_tmp = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                json.zeroize();
                return Err(RelayError::Io(format!(
                    "failed to create keystore temp file {}: {err}",
                    candidate.display()
                )));
            }
        }
    }
    let Some((tmp_path, mut file)) = opened_tmp else {
        json.zeroize();
        return Err(RelayError::Io(
            "failed to allocate unique temporary keystore file".to_owned(),
        ));
    };

    let write_result = (|| -> std::io::Result<()> {
        file.write_all(json.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    json.zeroize();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(RelayError::Io(format!(
            "failed to write keystore temp file {}: {err}",
            tmp_path.display()
        )));
    }

    match fs::hard_link(&tmp_path, target) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            sync_parent_dir(parent);
            Ok(WriteKeyOutcome::Created)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            Ok(WriteKeyOutcome::AlreadyExists)
        }
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            match fs::symlink_metadata(target) {
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                    fs::rename(&tmp_path, target).map_err(|e| {
                        let _ = fs::remove_file(&tmp_path);
                        RelayError::Io(format!(
                            "failed to finalize keystore file {}: {e}",
                            target.display()
                        ))
                    })?;
                    sync_parent_dir(parent);
                    Ok(WriteKeyOutcome::Created)
                }
                Ok(_) => {
                    let _ = fs::remove_file(&tmp_path);
                    Ok(WriteKeyOutcome::AlreadyExists)
                }
                Err(meta_err) => {
                    let _ = fs::remove_file(&tmp_path);
                    Err(RelayError::Io(format!(
                        "failed inspecting keystore file {}: {meta_err}",
                        target.display()
                    )))
                }
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(RelayError::Io(format!(
                "failed to finalize keystore file {}: {err}",
                target.display()
            )))
        }
    }
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

#[cfg(unix)]
fn restrict_dir_permissions(dir: &Path) -> Result<(), RelayError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
        RelayError::Io(format!(
            "failed to restrict keystore directory {}: {e}",
            dir.display()
        ))
    })
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_dir: &Path) -> Result<(), RelayError> {
    Ok(())
}

#[cfg(unix)]
fn open_restricted_lock_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_restricted_lock_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn create_restricted_temp_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_restricted_temp_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whisper_relay::{SeatSessionPubkey, WhisperRelayCoordinator, WhisperTableConfig};
    use league_seat_types::{AssetId, IntentHeader, OfferSide, TableMode};

    #[test]
    fn keystore_generates_persists_redacts_and_signs_whispers() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut store = LocalKeyStore::open(tmp.path()).unwrap_or_else(|e| panic!("open: {e}"));
        assert!(store.dir().ends_with(".league"));
        assert!(store.dir().exists());

        let pub0 = store
            .ensure_seat_key(TableId(91), 0)
            .unwrap_or_else(|e| panic!("ensure seat 0: {e}"));
        let pub1 = store
            .ensure_seat_key(TableId(91), 1)
            .unwrap_or_else(|e| panic!("ensure seat 1: {e}"));
        assert_eq!(pub0.len(), 64);
        assert_eq!(pub1.len(), 64);
        assert_ne!(pub0, pub1);

        let key_path = store.key_file_path(TableId(91), 0);
        let key_json = fs::read_to_string(&key_path).unwrap_or_else(|e| panic!("read key: {e}"));
        assert!(key_json.contains("ed25519_secret_hex"));
        let dbg = format!("{store:?}");
        assert_eq!(dbg, "LocalKeyStore(<redacted>)");
        // Ensure no secret hex from disk ever leaks in Debug formatting.
        let disk_rec: serde_json::Value =
            serde_json::from_str(&key_json).unwrap_or_else(|e| panic!("json: {e}"));
        let secret_hex = disk_rec["ed25519_secret_hex"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(!dbg.contains(&secret_hex));
        assert!(!pub0.eq_ignore_ascii_case(&secret_hex));

        // Re-opening loads identical public key without regenerating.
        let mut store_reloaded =
            LocalKeyStore::open(tmp.path()).unwrap_or_else(|e| panic!("reopen: {e}"));
        let pub0_again = store_reloaded
            .ensure_seat_key(TableId(91), 0)
            .unwrap_or_else(|e| panic!("reload seat 0: {e}"));
        assert_eq!(pub0_again, pub0);

        // Signed envelope passes strict WhisperRelayCoordinator verification.
        let env = store_reloaded
            .sign_whisper(&UnsignedWhisperEnvelope {
                table_id: TableId(91),
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 2,
                    unit_price_cred: 1_500,
                    domain_id: None,
                },
                untrusted_body: "Bidding 2 Raw(0).".to_owned(),
            })
            .unwrap_or_else(|e| panic!("sign whisper: {e}"));
        let cfg = WhisperTableConfig {
            table_id: TableId(91),
            mode: TableMode::Game,
            seat_count: 2,
            seats: vec![
                SeatSessionPubkey {
                    seat: 0,
                    guild: "Alpha".to_owned(),
                    ed25519_pubkey_hex: pub0,
                },
                SeatSessionPubkey {
                    seat: 1,
                    guild: "Beta".to_owned(),
                    ed25519_pubkey_hex: pub1,
                },
            ],
        };
        let mut coord =
            WhisperRelayCoordinator::new(cfg, 1, 1).unwrap_or_else(|e| panic!("coord: {e}"));
        assert!(coord.ingest_signed_envelope(&env).is_ok());

        // Zero seed file on disk is rejected fail-closed.
        let bad_path = store.key_file_path(TableId(91), 2);
        let bad_json = serde_json::json!({
            "version": KEYSTORE_SCHEMA_VERSION,
            "table_id": 91_u64,
            "seat": 2_u8,
            "ed25519_pubkey_hex": "00".repeat(32),
            "ed25519_secret_hex": "00".repeat(32)
        });
        fs::write(&bad_path, bad_json.to_string()).unwrap_or_else(|e| panic!("write bad: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 2).is_err());

        // Cached re-ensure returns identical pubkey, opening `.league` directly reuses path,
        // and every malformed/mismatched key file variant fails closed.
        let cached_again = store_reloaded
            .ensure_seat_key(TableId(91), 0)
            .unwrap_or_else(|e| panic!("cache hit: {e}"));
        assert_eq!(cached_again, pub0_again);
        let direct_store = LocalKeyStore::open(store.dir()).unwrap_or_else(|e| panic!("dir: {e}"));
        assert_eq!(direct_store.dir(), store.dir());
        assert_eq!(
            format!("{:?}", store_reloaded.keys.values().next()),
            "Some(SeatSigningKey(<redacted>))"
        );

        let malformed = store_reloaded.key_file_path(TableId(91), 3);
        fs::write(&malformed, "{not json").unwrap_or_else(|e| panic!("write malformed: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 3).is_err());

        let wrong_meta = store_reloaded.key_file_path(TableId(91), 4);
        fs::write(
            &wrong_meta,
            serde_json::json!({
                "version": KEYSTORE_SCHEMA_VERSION,
                "table_id": 999_u64,
                "seat": 4_u8,
                "ed25519_pubkey_hex": "11".repeat(32),
                "ed25519_secret_hex": "11".repeat(32)
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write wrong_meta: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 4).is_err());

        let bad_hex = store_reloaded.key_file_path(TableId(91), 5);
        fs::write(
            &bad_hex,
            serde_json::json!({
                "version": KEYSTORE_SCHEMA_VERSION,
                "table_id": 91_u64,
                "seat": 5_u8,
                "ed25519_pubkey_hex": "11".repeat(32),
                "ed25519_secret_hex": "zzzz"
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write bad_hex: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 5).is_err());

        let short_seed = store_reloaded.key_file_path(TableId(91), 6);
        fs::write(
            &short_seed,
            serde_json::json!({
                "version": KEYSTORE_SCHEMA_VERSION,
                "table_id": 91_u64,
                "seat": 6_u8,
                "ed25519_pubkey_hex": "11".repeat(32),
                "ed25519_secret_hex": "11".repeat(16)
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write short_seed: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 6).is_err());

        let pub_mismatch = store_reloaded.key_file_path(TableId(91), 7);
        fs::write(
            &pub_mismatch,
            serde_json::json!({
                "version": KEYSTORE_SCHEMA_VERSION,
                "table_id": 91_u64,
                "seat": 7_u8,
                "ed25519_pubkey_hex": "ff".repeat(32),
                "ed25519_secret_hex": "11".repeat(32)
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write pub_mismatch: {e}"));
        assert!(store_reloaded.ensure_seat_key(TableId(91), 7).is_err());

        // Domain-separated signing & strict verification round-trip.
        let domain = b"merchant-league/v2/test-domain\0";
        let payload = b"seat=0;action=join";
        let sig = store_reloaded
            .sign_domain_bytes(TableId(91), 0, domain, payload)
            .unwrap_or_else(|e| panic!("sign_domain_bytes: {e}"));
        assert!(verify_ed25519_domain_signature(&pub0_again, domain, payload, &sig).is_ok());
        assert!(verify_ed25519_domain_signature(&pub0_again, domain, b"tampered", &sig).is_err());
        assert!(
            verify_ed25519_domain_signature(
                &store_reloaded
                    .ensure_seat_key(TableId(91), 1)
                    .unwrap_or_else(|e| panic!("ensure seat 1: {e}")),
                domain,
                payload,
                &sig,
            )
            .is_err()
        );
        assert!(verify_ed25519_domain_signature("short", domain, payload, &sig).is_err());
        assert!(verify_ed25519_domain_signature(&pub0_again, domain, payload, "short").is_err());
    }

    #[test]
    fn resolve_dir_is_pure_and_concurrent_ensure_seat_key_never_clobbers() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let nonexistent = tmp.path().join("readonly_parent");
        let resolved_a = LocalKeyStore::resolve_dir(&nonexistent);
        assert_eq!(resolved_a, nonexistent.join(LEAGUE_KEYSTORE_DIR_NAME));
        assert!(!nonexistent.exists());
        assert!(!resolved_a.exists());

        let already_dot_league = tmp.path().join(LEAGUE_KEYSTORE_DIR_NAME);
        assert_eq!(
            LocalKeyStore::resolve_dir(&already_dot_league),
            already_dot_league
        );

        let base = tmp.path().join("shared_save");
        let _seed_store = LocalKeyStore::open(&base).unwrap_or_else(|e| panic!("open: {e}"));
        let pubkeys: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let base_ref = &base;
                    scope.spawn(move || {
                        let mut ks = LocalKeyStore::open(base_ref)
                            .unwrap_or_else(|e| panic!("open thread: {e}"));
                        ks.ensure_seat_key(TableId(404), 0)
                            .unwrap_or_else(|e| panic!("ensure thread: {e}"))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| panic!("worker thread panicked"))
                })
                .collect()
        });
        assert!(!pubkeys[0].is_empty());
        for pk in &pubkeys {
            assert_eq!(pk, &pubkeys[0]);
        }

        // Direct write_key_file_atomic never overwrites an existing key file.
        let ks_after = LocalKeyStore::open(&base).unwrap_or_else(|e| panic!("open after: {e}"));
        let existing_path = ks_after.key_file_path(TableId(404), 0);
        let other_secret = [0x99_u8; 32];
        let other_pub = ed25519_pubkey_hex_from_secret(&other_secret);
        let outcome =
            write_key_file_atomic(&existing_path, TableId(404), 0, &other_pub, &other_secret)
                .unwrap_or_else(|e| panic!("write_key_file_atomic: {e}"));
        assert_eq!(outcome, WriteKeyOutcome::AlreadyExists);
        let mut ks_verify = LocalKeyStore::open(&base).unwrap_or_else(|e| panic!("verify: {e}"));
        assert_eq!(
            ks_verify
                .ensure_seat_key(TableId(404), 0)
                .unwrap_or_else(|e| panic!("reload: {e}")),
            pubkeys[0]
        );
    }
}
