//! Certificates of servers whose address a DNS override replaces with another.
//!
//! The HTTP client connects to the address in a URL, and expects a certificate for it.
//! The server has one for the address that the client asked for.

use rustls::{
    ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use rustls_platform_verifier::Verifier;
use std::{net::IpAddr, sync::Arc};

/// Trusts what the system trusts, if the certificate is for `address`.
pub(super) fn tls_config(address: IpAddr, protocols: &[&str]) -> Result<ClientConfig, Error> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = CertifiedFor {
        address,
        verifier: Arc::new(Verifier::new(provider.clone())?),
    };
    trusting(verifier, provider, protocols)
}

fn trusting(
    verifier: CertifiedFor,
    provider: Arc<CryptoProvider>,
    protocols: &[&str],
) -> Result<ClientConfig, Error> {
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = protocols
        .iter()
        .map(|name| name.as_bytes().into())
        .collect();
    Ok(config)
}

#[derive(Debug)]
struct CertifiedFor {
    address: IpAddr,
    verifier: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for CertifiedFor {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _connected_to: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let name = ServerName::from(self.address);
        self.verifier
            .verify_server_cert(end_entity, intermediates, &name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verifier.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verifier.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{RootCertStore, client::WebPkiServerVerifier};

    #[test]
    fn the_certificate_must_be_for_the_address_that_was_asked_for() {
        let identity = rcgen::generate_simple_self_signed(["10.0.0.1".to_string()]).unwrap();
        let certificate = identity.cert.der();
        let mut trusted = RootCertStore::empty();
        trusted.add(certificate.clone()).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(trusted), provider)
            .build()
            .unwrap();
        let accepts = |asked_for: &str| {
            let verifier = CertifiedFor {
                address: asked_for.parse().unwrap(),
                verifier: verifier.clone(),
            };
            let connected_to = ServerName::try_from("127.0.0.1").unwrap();
            let now = UnixTime::now();
            verifier
                .verify_server_cert(certificate, &[], &connected_to, &[], now)
                .is_ok()
        };
        assert!(accepts("10.0.0.1"));
        assert!(!accepts("127.0.0.1"));
    }
}
