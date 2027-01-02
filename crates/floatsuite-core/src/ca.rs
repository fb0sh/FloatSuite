//! Local Root CA manager and LRU-cached dynamic leaf certificate signer for MITM TLS.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock, RwLock};

use rcgen::string::Ia5String;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use thiserror::Error;
use time::{Duration, OffsetDateTime};

/// File name of the persisted Root CA certificate in PEM format.
pub const CA_CERT_FILENAME: &str = "floatsuite-ca.crt";

/// File name of the persisted Root CA private key in PEM format.
pub const CA_KEY_FILENAME: &str = "floatsuite-ca.key";

const LEAF_CACHE_CAPACITY: usize = 2048;
const CA_COMMON_NAME: &str = "FloatSuite Local Root CA";
const CA_ORG_NAME: &str = "FloatSuite";

pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    // Project ruling selects `ring` to avoid pulling `aws-lc-rs` native build toolchains.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
}

pub(crate) fn shared_ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(ring_provider())))
}

/// Idempotently installs the `ring` crypto provider as the `rustls` process default.
pub fn ensure_crypto_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = ring_provider().install_default();
    });
}

/// Errors returned while loading, generating, exporting, or signing certificates.
#[derive(Debug, Error)]
pub enum CaError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("incomplete CA directory (expected both {CA_CERT_FILENAME} and {CA_KEY_FILENAME})")]
    IncompleteCaFiles,
    #[error("invalid hostname or IP for certificate SAN: {0}")]
    InvalidHost(String),
    #[error("certificate generation error: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("TLS config error: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("PEM parse error: {0}")]
    Pem(String),
}

struct LeafCertCache {
    map: HashMap<String, Arc<rustls::ServerConfig>>,
    order: VecDeque<String>,
}

impl LeafCertCache {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(256),
            order: VecDeque::with_capacity(256),
        }
    }

    fn get(&self, key: &str) -> Option<Arc<rustls::ServerConfig>> {
        self.map.get(key).map(Arc::clone)
    }

    fn insert(&mut self, key: String, val: Arc<rustls::ServerConfig>) -> Arc<rustls::ServerConfig> {
        if let Some(existing) = self.map.get(&key) {
            return Arc::clone(existing);
        }
        while self.map.len() >= LEAF_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, Arc::clone(&val));
        val
    }
}

type SingleFlightResult = Result<Arc<rustls::ServerConfig>, String>;

struct SingleFlightSlot {
    outcome: Mutex<Option<SingleFlightResult>>,
    ready: Condvar,
}

struct InFlightGuard<'a> {
    map: &'a Mutex<HashMap<String, Arc<SingleFlightSlot>>>,
    key: String,
    slot: Arc<SingleFlightSlot>,
    completed: bool,
}

impl InFlightGuard<'_> {
    fn finish(mut self, res: SingleFlightResult) {
        self.completed = true;
        {
            let mut in_flight = self.map.lock().unwrap_or_else(|e| e.into_inner());
            in_flight.remove(&self.key);
        }
        let mut outcome = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
        *outcome = Some(res);
        self.slot.ready.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            {
                let mut in_flight = self.map.lock().unwrap_or_else(|e| e.into_inner());
                in_flight.remove(&self.key);
            }
            let mut outcome = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
            if outcome.is_none() {
                *outcome = Some(Err("certificate generation aborted".to_owned()));
            }
            self.slot.ready.notify_all();
        }
    }
}

/// Root CA authority capable of exporting its public cert and signing cached leaf `ServerConfig`s.
pub struct CaAuthority {
    ca_cert_pem: String,
    ca_cert_der: Vec<u8>,
    issuer: Issuer<'static, KeyPair>,
    leaf_cache: RwLock<LeafCertCache>,
    in_flight: Mutex<HashMap<String, Arc<SingleFlightSlot>>>,
}

impl CaAuthority {
    /// Loads an existing Root CA from `ca_dir`, or generates and persists a new ECDSA P-256 CA.
    pub fn load_or_generate(ca_dir: &Path) -> Result<Self, CaError> {
        ensure_crypto_provider();
        fs::create_dir_all(ca_dir)?;

        let cert_path = ca_dir.join(CA_CERT_FILENAME);
        let key_path = ca_dir.join(CA_KEY_FILENAME);

        let (ca_cert_pem, ca_cert_der, issuer) = match (cert_path.is_file(), key_path.is_file()) {
            (true, true) => {
                let cert_pem = fs::read_to_string(&cert_path)?;
                let key_pem = fs::read_to_string(&key_path)?;
                let key_pair = KeyPair::from_pem(&key_pem)?;
                let cert_der = CertificateDer::from_pem_slice(cert_pem.as_bytes())
                    .map_err(|e| CaError::Pem(e.to_string()))?
                    .to_vec();
                let issuer = Issuer::from_ca_cert_pem(&cert_pem, key_pair)?;
                (cert_pem, cert_der, issuer)
            }
            (false, false) => {
                let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
                let mut params = CertificateParams::default();
                let mut dn = DistinguishedName::new();
                dn.push(DnType::CommonName, CA_COMMON_NAME);
                dn.push(DnType::OrganizationName, CA_ORG_NAME);
                params.distinguished_name = dn;
                params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
                params.key_usages = vec![
                    KeyUsagePurpose::KeyCertSign,
                    KeyUsagePurpose::CrlSign,
                    KeyUsagePurpose::DigitalSignature,
                ];
                let now = OffsetDateTime::now_utc();
                params.not_before = now - Duration::days(1);
                params.not_after = now + Duration::days(3650);

                let cert = params.self_signed(&key_pair)?;
                let cert_pem = cert.pem();
                let cert_der = cert.der().to_vec();
                let key_pem = key_pair.serialize_pem();

                fs::write(&cert_path, cert_pem.as_bytes())?;
                if let Err(err) = write_private_key(&key_path, key_pem.as_bytes()) {
                    let _ = fs::remove_file(&cert_path);
                    return Err(err);
                }

                let issuer = Issuer::new(params, key_pair);
                (cert_pem, cert_der, issuer)
            }
            _ => return Err(CaError::IncompleteCaFiles),
        };

        Ok(Self {
            ca_cert_pem,
            ca_cert_der,
            issuer,
            leaf_cache: RwLock::new(LeafCertCache::new()),
            in_flight: Mutex::new(HashMap::new()),
        })
    }

    /// Returns the Root CA certificate in PEM format.
    pub fn ca_cert_pem(&self) -> &str {
        &self.ca_cert_pem
    }

    /// Returns the Root CA certificate in DER format.
    pub fn ca_cert_der(&self) -> &[u8] {
        &self.ca_cert_der
    }

    /// Returns the uppercase colon-separated SHA-256 fingerprint of the Root CA certificate.
    pub fn ca_cert_sha256(&self) -> String {
        ca_cert_sha256_colon_hex(&self.ca_cert_der)
    }

    /// Writes the Root CA certificate in PEM format to `dest`.
    pub fn export_pem(&self, dest: &Path) -> Result<(), CaError> {
        write_with_parent(dest, self.ca_cert_pem.as_bytes())
    }

    /// Writes the Root CA certificate in DER format to `dest`.
    pub fn export_der(&self, dest: &Path) -> Result<(), CaError> {
        write_with_parent(dest, &self.ca_cert_der)
    }

    /// Fast lock-free-for-readers cache probe returning an already-signed `ServerConfig` for
    /// `host` without blocking or performing ECDSA key generation.
    pub fn cached_server_config_for_host(&self, host: &str) -> Option<Arc<rustls::ServerConfig>> {
        let trimmed = host.trim();
        if is_fast_path_cache_key(trimmed) {
            let cache = self.leaf_cache.read().unwrap_or_else(|e| e.into_inner());
            return cache.get(trimmed);
        }
        let (cache_key, _) = normalize_host_and_san(trimmed).ok()?;
        let cache = self.leaf_cache.read().unwrap_or_else(|e| e.into_inner());
        cache.get(&cache_key)
    }

    /// Signs (or retrieves from cache, with per-host single-flight deduplication) a
    /// `rustls::ServerConfig` for `host` advertising `http/1.1`.
    pub fn server_config_for_host(&self, host: &str) -> Result<Arc<rustls::ServerConfig>, CaError> {
        ensure_crypto_provider();
        let trimmed = host.trim();
        // Zero-alloc fast path for already-canonical lowercase ASCII DNS / IPv4 hosts.
        if is_fast_path_cache_key(trimmed) {
            let cache = self.leaf_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cfg) = cache.get(trimmed) {
                return Ok(cfg);
            }
        }

        let (cache_key, san) = normalize_host_and_san(trimmed)?;

        // Fast path: shared read lock (zero contention across concurrent TLS handshakes).
        {
            let cache = self.leaf_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cfg) = cache.get(&cache_key) {
                return Ok(cfg);
            }
        }

        // Single-flight deduplication: concurrent misses for the same host share one keygen+sign.
        let leader_guard = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            // Re-check cache while holding `in_flight` to avoid a race with a just-finished leader.
            {
                let cache = self.leaf_cache.read().unwrap_or_else(|e| e.into_inner());
                if let Some(cfg) = cache.get(&cache_key) {
                    return Ok(cfg);
                }
            }
            if let Some(existing_slot) = in_flight.get(&cache_key).cloned() {
                drop(in_flight);
                let mut outcome = existing_slot
                    .outcome
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                while outcome.is_none() {
                    outcome = existing_slot
                        .ready
                        .wait(outcome)
                        .unwrap_or_else(|e| e.into_inner());
                }
                return match outcome.as_ref().expect("single-flight result ready") {
                    Ok(cfg) => Ok(Arc::clone(cfg)),
                    Err(msg) => Err(CaError::Pem(msg.clone())),
                };
            }
            let slot = Arc::new(SingleFlightSlot {
                outcome: Mutex::new(None),
                ready: Condvar::new(),
            });
            in_flight.insert(cache_key.clone(), Arc::clone(&slot));
            InFlightGuard {
                map: &self.in_flight,
                key: cache_key.clone(),
                slot,
                completed: false,
            }
        };

        let signed = self.sign_leaf_config(&cache_key, san);
        match signed {
            Ok(arc) => {
                let final_arc = {
                    let mut cache = self.leaf_cache.write().unwrap_or_else(|e| e.into_inner());
                    cache.insert(cache_key, arc)
                };
                leader_guard.finish(Ok(Arc::clone(&final_arc)));
                Ok(final_arc)
            }
            Err(err) => {
                leader_guard.finish(Err(err.to_string()));
                Err(err)
            }
        }
    }

    fn sign_leaf_config(
        &self,
        cache_key: &str,
        san: SanType,
    ) -> Result<Arc<rustls::ServerConfig>, CaError> {
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cache_key.to_owned());
        params.distinguished_name = dn;
        params.is_ca = IsCa::NoCa;
        params.subject_alt_names = vec![san];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(365);

        let leaf_cert = params.signed_by(&leaf_key, &self.issuer)?;
        let leaf_cert_der = CertificateDer::from(leaf_cert.der().to_vec());
        let leaf_key_der = PrivateKeyDer::try_from(leaf_key.serialize_der())
            .map_err(|e| CaError::Pem(e.to_string()))?;

        let mut server_config =
            rustls::ServerConfig::builder_with_provider(shared_ring_provider())
                .with_safe_default_protocol_versions()?
                .with_no_client_auth()
                .with_single_cert(vec![leaf_cert_der], leaf_key_der)?;
        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(server_config))
    }
}

#[inline]
fn is_fast_path_cache_key(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.bytes().all(|b| {
            b.is_ascii()
                && !b.is_ascii_uppercase()
                && !b.is_ascii_whitespace()
                && !matches!(b, b':' | b'/' | b'\\' | b'[' | b']' | b'@' | b'?' | b'#')
        })
}

fn normalize_host_and_san(host: &str) -> Result<(String, SanType), CaError> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err(CaError::InvalidHost(host.to_string()));
    }

    if trimmed.starts_with('[') || trimmed.ends_with(']') {
        let inner = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .ok_or_else(|| CaError::InvalidHost(host.to_string()))?;
        let ip = inner
            .parse::<IpAddr>()
            .map_err(|_| CaError::InvalidHost(host.to_string()))?;
        return Ok((ip.to_string(), SanType::IpAddress(ip)));
    }

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok((ip.to_string(), SanType::IpAddress(ip)));
    }

    if trimmed.bytes().any(|b| {
        b == b':'
            || b.is_ascii_whitespace()
            || matches!(b, b'/' | b'\\' | b'[' | b']' | b'@' | b'?' | b'#')
    }) {
        return Err(CaError::InvalidHost(host.to_string()));
    }

    let lowered = trimmed.to_ascii_lowercase();
    let dns = Ia5String::try_from(lowered.clone())
        .map_err(|_| CaError::InvalidHost(host.to_string()))?;
    Ok((lowered, SanType::DnsName(dns)))
}

/// Formats the SHA-256 fingerprint of a DER-encoded X.509 certificate as uppercase
/// colon-separated hex pairs (e.g. `AA:BB:CC:...`).
pub fn ca_cert_sha256_colon_hex(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut out = String::with_capacity(digest.len() * 3 - 1);
    for (idx, b) in digest.iter().enumerate() {
        if idx > 0 {
            out.push(':');
        }
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02X}"));
    }
    out
}

/// Reads an existing PEM Root CA file from disk (without generating one) and returns its
/// colon-separated SHA-256 fingerprint, or `None` if not yet generated or unreadable.
pub fn read_existing_ca_sha256_fingerprint(ca_cert_path: &Path) -> Option<String> {
    let pem = fs::read(ca_cert_path).ok()?;
    let der = CertificateDer::from_pem_slice(&pem).ok()?;
    Some(ca_cert_sha256_colon_hex(der.as_ref()))
}

fn write_with_parent(dest: &Path, bytes: &[u8]) -> Result<(), CaError> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, bytes)?;
    Ok(())
}

fn write_private_key(path: &Path, bytes: &[u8]) -> Result<(), CaError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_generates_persists_exports_and_signs_cached_leaf_cert() {
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let export_dir = tempfile::tempdir().expect("export tempdir");

        let ca1 = CaAuthority::load_or_generate(ca_dir.path()).expect("generate ca");
        let cert_path = ca_dir.path().join(CA_CERT_FILENAME);
        let key_path = ca_dir.path().join(CA_KEY_FILENAME);
        assert!(cert_path.is_file());
        assert!(key_path.is_file());

        let ca2 = CaAuthority::load_or_generate(ca_dir.path()).expect("reload ca");
        assert_eq!(ca1.ca_cert_pem(), ca2.ca_cert_pem());
        assert_eq!(ca1.ca_cert_der(), ca2.ca_cert_der());

        let pem_out = export_dir.path().join("exported.crt");
        let der_out = export_dir.path().join("exported.der");
        ca2.export_pem(&pem_out).expect("export pem");
        ca2.export_der(&der_out).expect("export der");
        assert_eq!(
            std::fs::read_to_string(&pem_out).expect("read pem"),
            ca2.ca_cert_pem()
        );
        assert_eq!(std::fs::read(&der_out).expect("read der"), ca2.ca_cert_der());

        let cfg1 = ca2
            .server_config_for_host("api.example.com")
            .expect("dns leaf config");
        let cfg2 = ca2
            .server_config_for_host("API.Example.COM")
            .expect("cached dns leaf config");
        assert!(Arc::ptr_eq(&cfg1, &cfg2));
        assert_eq!(cfg1.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let ip_cfg = ca2
            .server_config_for_host("127.0.0.1")
            .expect("ip leaf config");
        assert_eq!(ip_cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let ipv6_cfg = ca2
            .server_config_for_host("[::1]")
            .expect("ipv6 leaf config");
        assert_eq!(ipv6_cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn leaf_cert_includes_authority_key_identifier_extension() {
        // DER encoding of OID 2.5.29.35 (id-ce-authorityKeyIdentifier).
        const AKI_OID_DER: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x23];

        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let ca_fresh = CaAuthority::load_or_generate(ca_dir.path()).expect("generate ca");
        let ca_reloaded = CaAuthority::load_or_generate(ca_dir.path()).expect("reload ca");

        for (label, ca) in [("fresh", &ca_fresh), ("reloaded", &ca_reloaded)] {
            let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("leaf key");
            let (_, san) = normalize_host_and_san("aki.example.test").expect("san");
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::NoCa;
            params.subject_alt_names = vec![san];
            params.use_authority_key_identifier_extension = true;
            let leaf = params.signed_by(&leaf_key, &ca.issuer).expect("sign leaf");
            assert!(
                leaf.der().windows(AKI_OID_DER.len()).any(|w| w == AKI_OID_DER),
                "{label} CA leaf cert missing Authority Key Identifier OID"
            );
        }
    }

    #[test]
    fn rejects_invalid_bracketed_non_ips_and_ports_in_dns_sans() {
        for bad in [
            "",
            "   ",
            "[example.com]",
            "[not-an-ip]",
            "[::1",
            "::1]",
            "[]",
            "example.com:443",
            "example.com:8080",
            "foo bar.com",
            "example.com/path",
            "user@example.com",
            "example.com#frag",
        ] {
            assert!(
                matches!(normalize_host_and_san(bad), Err(CaError::InvalidHost(_))),
                "expected InvalidHost for {bad:?}"
            );
        }

        // Valid forms still succeed.
        assert!(matches!(
            normalize_host_and_san("[::1]"),
            Ok((ref k, SanType::IpAddress(_))) if k == "::1"
        ));
        assert!(matches!(
            normalize_host_and_san("127.0.0.1"),
            Ok((ref k, SanType::IpAddress(_))) if k == "127.0.0.1"
        ));
        assert!(matches!(
            normalize_host_and_san("API.Example.COM"),
            Ok((ref k, SanType::DnsName(_))) if k == "api.example.com"
        ));
    }

    #[test]
    fn cleans_up_orphaned_cert_when_private_key_write_fails() {
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let cert_path = ca_dir.path().join(CA_CERT_FILENAME);
        let key_path = ca_dir.path().join(CA_KEY_FILENAME);

        // Make key_path a directory so `key_path.is_file()` is false and opening it for write fails.
        std::fs::create_dir(&key_path).expect("create blocking key dir");

        let err = CaAuthority::load_or_generate(ca_dir.path())
            .err()
            .expect("expected I/O error writing key over directory");
        assert!(matches!(err, CaError::Io(_)), "expected Io error, got {err:?}");
        assert!(
            !cert_path.exists(),
            "orphaned {CA_CERT_FILENAME} must be removed when key write fails"
        );
    }

    #[test]
    fn concurrent_single_flight_deduplicates_leaf_signing_and_cached_lookup_hits() {
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let ca = Arc::new(CaAuthority::load_or_generate(ca_dir.path()).expect("generate ca"));
        assert!(ca.cached_server_config_for_host("race.example.test").is_none());

        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let ca_c = Arc::clone(&ca);
            let b_c = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b_c.wait();
                ca_c.server_config_for_host("RACE.Example.Test")
                    .expect("sign leaf")
            }));
        }
        let configs: Vec<Arc<rustls::ServerConfig>> =
            handles.into_iter().map(|h| h.join().expect("join")).collect();
        for cfg in &configs[1..] {
            assert!(
                Arc::ptr_eq(&configs[0], cfg),
                "all concurrent single-flight callers must receive the exact same Arc<ServerConfig>"
            );
        }
        let cached = ca
            .cached_server_config_for_host("race.example.test")
            .expect("cached hit");
        assert!(Arc::ptr_eq(&configs[0], &cached));
    }

    #[test]
    fn cached_server_config_fast_path_handles_lowercase_dns_ipv4_ipv6_and_invalid_hosts() {
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let ca = CaAuthority::load_or_generate(ca_dir.path()).expect("generate ca");

        let dns = ca
            .server_config_for_host("fast.example.com")
            .expect("sign dns");
        let ip4 = ca.server_config_for_host("127.0.0.1").expect("sign ipv4");
        let ip6 = ca.server_config_for_host("[::1]").expect("sign ipv6");

        // Zero-alloc lowercase ASCII fast-path hits.
        assert!(Arc::ptr_eq(
            &dns,
            &ca.cached_server_config_for_host("fast.example.com")
                .expect("fast dns hit")
        ));
        assert!(Arc::ptr_eq(
            &ip4,
            &ca.cached_server_config_for_host("127.0.0.1")
                .expect("fast ipv4 hit")
        ));
        // Slow-path fallback (uppercase, whitespace, bracketed IPv6).
        assert!(Arc::ptr_eq(
            &dns,
            &ca.cached_server_config_for_host("  FAST.Example.COM ")
                .expect("slow dns hit")
        ));
        assert!(Arc::ptr_eq(
            &ip6,
            &ca.cached_server_config_for_host("[::1]")
                .expect("slow ipv6 hit")
        ));
        // Invalid hosts return None without panicking.
        for bad in ["", "   ", "fast.example.com:443", "[bad]", "a/b"] {
            assert!(ca.cached_server_config_for_host(bad).is_none());
        }
    }
}
