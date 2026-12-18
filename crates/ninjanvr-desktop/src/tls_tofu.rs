use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};
use url::Url;

pub fn default_rustls_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn ensure_rustls_crypto_provider() {
    if CryptoProvider::get_default().is_none()
        && rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .is_err()
    {
        tracing::trace!("rustls process-default CryptoProvider initialized concurrently");
    }
}

pub fn build_native_root_store() -> Arc<RootCertStore> {
    let mut store = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = store.add(cert);
    }
    Arc::new(store)
}

pub fn cert_sha256_hex(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Verifies server TLS certificates against the OS native CA root store first, falling back ONLY
/// to an exact operator-approved leaf SHA-256 fingerprint (TOFU) when configured on a profile.
#[derive(Debug)]
pub struct PinnedOrNativeVerifier {
    webpki: Option<Arc<WebPkiServerVerifier>>,
    provider: Arc<CryptoProvider>,
    pinned_leaf_sha256: Option<String>,
}

impl PinnedOrNativeVerifier {
    pub fn new(roots: Arc<RootCertStore>, pinned_leaf_sha256: Option<String>) -> Self {
        let provider = default_rustls_crypto_provider();
        let webpki = if roots.is_empty() {
            None
        } else {
            WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
                .build()
                .ok()
        };
        let normalized_pin = pinned_leaf_sha256
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64);
        Self {
            webpki,
            provider,
            pinned_leaf_sha256: normalized_pin,
        }
    }
}

impl ServerCertVerifier for PinnedOrNativeVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if let Some(verifier) = &self.webpki
            && let Ok(valid) = verifier.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            )
        {
            return Ok(valid);
        }

        if let Some(expected_hex) = &self.pinned_leaf_sha256 {
            let actual_hex = cert_sha256_hex(end_entity.as_ref());
            if constant_time_eq_ascii(actual_hex.as_bytes(), expected_hex.as_bytes()) {
                return Ok(ServerCertVerified::assertion());
            }
        }

        Err(RustlsError::General(
            "untrusted server TLS certificate".to_string(),
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn constant_time_eq_ascii(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn build_tls_client_config(
    roots: Arc<RootCertStore>,
    pinned_leaf_sha256: Option<String>,
) -> Result<ClientConfig, RustlsError> {
    let provider = default_rustls_crypto_provider();
    let verifier = Arc::new(PinnedOrNativeVerifier::new(roots, pinned_leaf_sha256));
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

#[derive(Debug)]
struct CaptureLeafVerifier {
    provider: Arc<CryptoProvider>,
    captured_sha256: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for CaptureLeafVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if let Ok(mut guard) = self.captured_sha256.lock() {
            *guard = Some(cert_sha256_hex(end_entity.as_ref()));
        }
        Err(RustlsError::General("probe capture complete".to_string()))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Verifies whether `server_url` fails specifically at TLS certificate validation under `(roots, pinned)`.
/// If the TLS handshake succeeds (meaning any upstream HTTP error was a timeout/reset rather than an
/// untrusted certificate), returns `None`. Only when TLS certificate verification fails does it capture
/// and return the peer leaf `(sha256_fingerprint, host)` for TOFU approval.
pub async fn inspect_untrusted_peer_leaf_if_cert_rejected(
    roots: Arc<RootCertStore>,
    server_url: &str,
    pinned_leaf_sha256: Option<String>,
) -> Option<(String, String)> {
    let parsed = Url::parse(server_url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_string();
    let port = parsed.port_or_known_default()?;
    let server_name = ServerName::try_from(host.clone()).ok()?;

    let verify_cfg = build_tls_client_config(roots, pinned_leaf_sha256).ok()?;
    let verify_connector = tokio_rustls::TlsConnector::from(Arc::new(verify_cfg));
    let tcp = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .ok()?
    .ok()?;
    match tokio::time::timeout(
        Duration::from_secs(3),
        verify_connector.connect(server_name, tcp),
    )
    .await
    {
        Ok(Ok(_valid_tls_stream)) => return None,
        Err(_handshake_timeout) => return None,
        Ok(Err(tls_io_err)) => {
            let msg = tls_io_err.to_string().to_ascii_lowercase();
            if !msg.contains("certificate")
                && !msg.contains("untrusted")
                && !msg.contains("unknownissuer")
            {
                return None;
            }
        }
    }
    inspect_peer_leaf_fingerprint(server_url).await
}

/// Connects briefly to an `https://` endpoint solely to inspect its leaf certificate SHA-256
/// fingerprint (aborting the TLS handshake before sending any application bytes or credentials).
pub async fn inspect_peer_leaf_fingerprint(server_url: &str) -> Option<(String, String)> {
    let parsed = Url::parse(server_url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_string();
    let port = parsed.port_or_known_default()?;
    let server_name = ServerName::try_from(host.clone()).ok()?;

    let captured = Arc::new(Mutex::new(None));
    let provider = default_rustls_crypto_provider();
    let verifier = Arc::new(CaptureLeafVerifier {
        provider: provider.clone(),
        captured_sha256: captured.clone(),
    });
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let tcp = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .ok()?
    .ok()?;
    let _ = tokio::time::timeout(Duration::from_secs(3), connector.connect(server_name, tcp)).await;
    let fp = captured.lock().ok().and_then(|mut g| g.take())?;
    Some((fp, host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_verifier_rejects_unpinned_and_wrong_pin_but_accepts_exact_tofu_pin() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let der_a = cert_a.cert.der().clone();
        let der_b = cert_b.cert.der().clone();
        let fp_a = cert_sha256_hex(der_a.as_ref());
        let server_name = ServerName::try_from("localhost").unwrap();
        let empty_roots = Arc::new(RootCertStore::empty());

        let unpinned = PinnedOrNativeVerifier::new(empty_roots.clone(), None);
        assert!(
            unpinned
                .verify_server_cert(&der_a, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );

        let pinned_a = PinnedOrNativeVerifier::new(empty_roots, Some(fp_a));
        assert!(
            pinned_a
                .verify_server_cert(&der_a, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );
        assert!(
            pinned_a
                .verify_server_cert(&der_b, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );
    }

    #[test]
    fn default_aws_lc_rs_provider_installs_idempotently_and_exposes_pq_hybrid_kx() {
        ensure_rustls_crypto_provider();
        ensure_rustls_crypto_provider();
        assert!(CryptoProvider::get_default().is_some());
        let provider = default_rustls_crypto_provider();
        assert_eq!(
            provider.kx_groups.first().map(|g| g.name()),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        assert!(reqwest::Client::builder().no_proxy().build().is_ok());
    }
}
