//! The TLS connection to the core. Both ends are known by their keys alone.
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{fmt, fs, io::Write, path::Path, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream, rustls::{self, CertificateError, ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier}, crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject}}};

pub fn fingerprint(c: &CertificateDer) -> String { Sha256::digest(c).iter().map(|b| format!("{b:02x}")).collect() }

/// This machine's certificate, key and fingerprint. The key is made here and never leaves.
pub fn identity(home: &Path) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, String)> {
    let (crt, key) = (home.join("client.crt"), home.join("client.key"));
    if !crt.exists() {
        fs::create_dir_all(home)?;
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        let mut params = rcgen::CertificateParams::new(vec!["hermod-client".into()])?;
        params.not_after = rcgen::date_time_ymd(2126, 1, 1);
        let _ = fs::remove_file(&key);
        let mut open = fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        // On Windows the profile folder already keeps other users out.
        open.write(true).create_new(true).open(&key)?.write_all(pair.serialize_pem().as_bytes())?;
        fs::write(&crt, params.self_signed(&pair)?.pem())?;
    }
    let cert = CertificateDer::from_pem_file(&crt).context("client.crt")?;
    let mine = fingerprint(&cert);
    Ok((cert, PrivateKeyDer::from_pem_file(&key).context("client.key")?, mine))
}

/// Accepts the one core this machine joined.
struct Core { fingerprint: String, crypto: Arc<CryptoProvider> }
impl fmt::Debug for Core { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("Core") } }

impl ServerCertVerifier for Core {
    fn verify_server_cert(&self, c: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, Error> {
        if fingerprint(c) == self.fingerprint { Ok(ServerCertVerified::assertion()) } else { Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)) }
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> { Err(Error::General("TLS 1.3 only".into())) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(m, c, d, &self.crypto.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { self.crypto.signature_verification_algorithms.supported_schemes() }
}

pub async fn connect(home: &Path, core: &str, known: &str) -> Result<TlsStream<TcpStream>> {
    let (cert, key, _) = identity(home)?;
    let crypto = Arc::new(aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(crypto.clone()).with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous().with_custom_certificate_verifier(Arc::new(Core { fingerprint: known.into(), crypto })).with_client_auth_cert(vec![cert], key)?;
    config.alpn_protocols = vec![b"hermod-node/1".to_vec()];
    let connect = async {
        let tcp = TcpStream::connect(core).await?;
        tcp.set_nodelay(true)?;
        TlsConnector::from(Arc::new(config)).connect(ServerName::try_from("hermod-core")?, tcp).await.context("the core was refused, or refused this machine")
    };
    tokio::time::timeout(Duration::from_secs(10), connect).await.context("no answer")?
}
