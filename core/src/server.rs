//! One TLS 1.3 port for the UI and the nodes. Every peer proves its own private key; its fingerprint decides what it may do.
use crate::store::Store;
use crate::{api, engine::Engine};
use anyhow::{Context, Result};
use hyper_util::{rt::{TokioExecutor, TokioIo}, server::conn::auto::Builder, service::TowerToHyperService};
use sha2::{Digest, Sha256};
use std::{fmt, io::Write, os::unix::fs::OpenOptionsExt, path::Path as FilePath, sync::Arc, time::Duration};
use tokio::net::TcpListener;
use tokio_rustls::{TlsAcceptor, rustls::{self, CertificateError, DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme,
    client::danger::HandshakeSignatureValid, crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, UnixTime, pem::PemObject}, server::danger::{ClientCertVerified, ClientCertVerifier}}};

const NODE: &[u8] = b"hermod-node/1";

pub fn fingerprint(c: &CertificateDer) -> String { Sha256::digest(c).iter().map(|b| format!("{b:02x}")).collect() }

/// Knows peers by key alone. The TLS 1.3 signature shows that the peer holds the private one.
struct Peers { store: Store, crypto: Arc<CryptoProvider> }
impl fmt::Debug for Peers { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("Peers") } }

impl ClientCertVerifier for Peers {
    fn root_hint_subjects(&self) -> &[DistinguishedName] { &[] }
    fn verify_client_cert(&self, c: &CertificateDer, _: &[CertificateDer], _: UnixTime) -> Result<ClientCertVerified, TlsError> {
        match self.store.peer(&fingerprint(c)) {
            Some(_) => Ok(ClientCertVerified::assertion()),
            None => Err(TlsError::InvalidCertificate(CertificateError::ApplicationVerificationFailure)),
        }
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> { Err(TlsError::General("TLS 1.3 only".into())) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &self.crypto.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { self.crypto.signature_verification_algorithms.supported_schemes() }
}

/// The core's certificate, made on the first start. Peers keep a copy and accept no other.
pub fn identity(home: &FilePath) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let (crt, key) = (home.join("core.crt"), home.join("core.key"));
    if !crt.exists() {
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        let mut params = rcgen::CertificateParams::new(vec!["hermod-core".into()])?;
        params.not_after = rcgen::date_time_ymd(2126, 1, 1);
        let _ = std::fs::remove_file(&key);
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&key)?.write_all(pair.serialize_pem().as_bytes())?;
        std::fs::write(&crt, params.self_signed(&pair)?.pem())?;
    }
    Ok((CertificateDer::from_pem_file(&crt).context("core.crt")?, PrivateKeyDer::from_pem_file(&key).context("core.key")?))
}

pub async fn serve(engine: Arc<Engine>, home: &FilePath) -> Result<()> {
    let crypto = Arc::new(aws_lc_rs::default_provider());
    let (cert, key) = identity(home)?;
    let mut tls = rustls::ServerConfig::builder_with_provider(crypto.clone()).with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(Peers { store: engine.store.clone(), crypto })).with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![NODE.to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind(&engine.config.listen).await.with_context(|| format!("cannot listen on {}", engine.config.listen))?;
    tracing::info!("listening on {}", listener.local_addr()?);
    let api = api::routes(engine.clone());
    loop {
        let (tcp, from) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => { tracing::warn!("accept: {e}"); tokio::time::sleep(Duration::from_millis(100)).await; continue }
        };
        let (acceptor, engine, api) = (acceptor.clone(), engine.clone(), api.clone());
        tokio::spawn(async move {
            let _ = tcp.set_nodelay(true);
            let tls = match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await {
                Ok(Ok(t)) => t,
                Ok(Err(e)) => return tracing::warn!(%from, "refused: {e}"),
                Err(_) => return,
            };
            let connection = tls.get_ref().1;
            let as_node = connection.alpn_protocol() == Some(NODE);
            let peer = connection.peer_certificates().and_then(|c| c.first()).and_then(|c| engine.store.peer(&fingerprint(c)));
            match peer {
                Some((role, name)) if role == "node" && as_node => { if let Err(e) = engine.nodes.attach(&name, tls).await { tracing::warn!(name, "{e:#}") } }
                Some((role, _)) if role == "ui" && !as_node => { let _ = Builder::new(TokioExecutor::new()).serve_connection_with_upgrades(TokioIo::new(tls), TowerToHyperService::new(api)).await; }
                _ => tracing::warn!(%from, ?peer, "refused: this key may not use this protocol"),
            }
        });
    }
}
