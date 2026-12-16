use crate::services::config::DatabaseConfig;
use anyhow::{Context, Result, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

const LIBPQ_ENV: [(&str, &str); 4] = [
    ("PGSSLMODE", "ssl_mode"),
    ("PGSSLROOTCERT", "ssl_root_cert"),
    ("PGSSLCERT", "ssl_cert"),
    ("PGSSLKEY", "ssl_key"),
];

fn option<'a>(cfg: &'a DatabaseConfig, name: &str) -> Option<&'a str> {
    cfg.options
        .get(name)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
}

pub fn ssl_mode(cfg: &DatabaseConfig) -> Result<SslMode> {
    Ok(match option(cfg, "ssl_mode") {
        None | Some("disable") => SslMode::Disable,
        Some("prefer") => SslMode::Prefer,
        Some("require") => SslMode::Require,
        Some("verify-ca") => SslMode::VerifyCa,
        Some("verify-full") => SslMode::VerifyFull,
        Some(other) => bail!(
            "Unsupported ssl_mode '{other}' for {}: use disable, prefer, require, verify-ca or verify-full",
            cfg.name
        ),
    })
}

pub fn libpq_env(cfg: &DatabaseConfig) -> Vec<(String, String)> {
    LIBPQ_ENV
        .iter()
        .filter_map(|(variable, name)| {
            option(cfg, name).map(|value| (variable.to_string(), value.to_string()))
        })
        .collect()
}

fn root_store(cfg: &DatabaseConfig, path: &str) -> Result<RootCertStore> {
    let certificates: Vec<CertificateDer<'static>> = if path == "system" {
        rustls_native_certs::load_native_certs().certs
    } else {
        CertificateDer::pem_file_iter(path)
            .and_then(|certificates| certificates.collect::<Result<_, _>>())
            .with_context(|| format!("Cannot read ssl_root_cert {path} for {}", cfg.name))?
    };
    let mut store = RootCertStore::empty();
    let (added, _) = store.add_parsable_certificates(certificates);
    if added == 0 {
        bail!(
            "ssl_root_cert {path} holds no usable certificate for {}",
            cfg.name
        );
    }
    Ok(store)
}

pub fn client_config(cfg: &DatabaseConfig, mode: SslMode) -> Result<ClientConfig> {
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let roots = option(cfg, "ssl_root_cert")
        .map(|path| root_store(cfg, path))
        .transpose()?;
    if roots.is_none() && matches!(mode, SslMode::VerifyCa | SslMode::VerifyFull) {
        bail!(
            "ssl_mode verify-ca and verify-full need ssl_root_cert (a CA file or \"system\") for {}",
            cfg.name
        );
    }
    let verifier = PostgresVerifier {
        webpki: roots
            .map(|roots| {
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                    .build()
            })
            .transpose()?,
        check_hostname: mode == SslMode::VerifyFull,
        algorithms: provider.signature_verification_algorithms,
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));

    Ok(match (option(cfg, "ssl_cert"), option(cfg, "ssl_key")) {
        (None, None) => builder.with_no_client_auth(),
        (Some(certificate_path), Some(key_path)) => {
            let certificates = CertificateDer::pem_file_iter(certificate_path)
                .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
                .with_context(|| {
                    format!("Cannot read ssl_cert {certificate_path} for {}", cfg.name)
                })?;
            let key = PrivateKeyDer::from_pem_file(key_path)
                .with_context(|| format!("Cannot read ssl_key {key_path} for {}", cfg.name))?;
            builder.with_client_auth_cert(certificates, key)?
        }
        _ => bail!("ssl_cert and ssl_key must be set together for {}", cfg.name),
    })
}

#[derive(Debug)]
struct PostgresVerifier {
    webpki: Option<Arc<WebPkiServerVerifier>>,
    check_hostname: bool,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PostgresVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let Some(webpki) = &self.webpki else {
            return Ok(ServerCertVerified::assertion());
        };
        match webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.check_hostname => Ok(ServerCertVerified::assertion()),
            outcome => outcome,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
