//! The rustls crypto provider every TLS endpoint uses: ring's cipher suites
//! and groups, with the post-quantum hybrid X25519MLKEM768
//! (draft-ietf-tls-ecdhe-mlkem) offered and preferred first.

use std::sync::{Arc, OnceLock};

use ml_kem::{Decapsulate, Encapsulate, KeyExport};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};

const ENCAPSULATION_KEY: usize = 1184;
const CIPHERTEXT: usize = 1088;
const X25519_SHARE: usize = 32;

/// The provider for every rustls client and server configuration.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        let mut provider = rustls::crypto::ring::default_provider();
        provider.kx_groups.insert(0, X25519_MLKEM768);
        Arc::new(provider)
    }))
}

/// A rustls server configuration builder over [`provider`], at its safe
/// default protocol versions.
#[must_use]
pub fn server_builder() -> rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier> {
    rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        // SAFETY: ring's provider carries TLS 1.2 and 1.3 suites, so the
        // default versions always have a suite.
        .expect("the provider has suites for the default protocol versions")
}

/// A rustls client configuration builder over [`provider`], at its safe
/// default protocol versions.
#[must_use]
pub fn client_builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        // SAFETY: ring's provider carries TLS 1.2 and 1.3 suites, so the
        // default versions always have a suite.
        .expect("the provider has suites for the default protocol versions")
}

/// Makes [`provider`] the process default, for configurations built
/// without naming one.
pub fn install_default() {
    // A default installed earlier is this same provider, or one a host
    // program chose; either stands.
    let _ = CryptoProvider::install_default(CryptoProvider::clone(&provider()));
}

/// X25519MLKEM768: an ML-KEM-768 share followed by an X25519 share, and a
/// secret of ML-KEM's 32 bytes followed by X25519's.
pub static X25519_MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

#[derive(Debug)]
struct X25519MlKem768;

fn invalid_share() -> Error {
    Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

fn random_seed() -> Result<ml_kem::Seed, Error> {
    let mut seed = ml_kem::Seed::default();
    getrandom::fill(&mut seed).map_err(|e| Error::General(format!("OS random source: {e}")))?;
    Ok(seed)
}

impl SupportedKxGroup for X25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = rustls::crypto::ring::kx_group::X25519.start()?;
        let ml_kem = ml_kem::DecapsulationKey768::from_seed(random_seed()?);
        let mut share = ml_kem.encapsulation_key().to_bytes().to_vec();
        share.extend_from_slice(classical.pub_key());
        Ok(Box::new(ActiveX25519MlKem768 {
            classical,
            ml_kem,
            share,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != ENCAPSULATION_KEY + X25519_SHARE {
            return Err(invalid_share());
        }
        let (ml_kem_share, classical_share) = client_share.split_at(ENCAPSULATION_KEY);
        let key_bytes =
            ml_kem::array::Array::try_from(ml_kem_share).map_err(|_| invalid_share())?;
        let key = ml_kem::EncapsulationKey768::new(&key_bytes).map_err(|_| invalid_share())?;
        let (ciphertext, ml_kem_secret) = key.encapsulate();
        let classical =
            rustls::crypto::ring::kx_group::X25519.start_and_complete(classical_share)?;
        let mut share = ciphertext.to_vec();
        share.extend_from_slice(&classical.pub_key);
        let mut secret = ml_kem_secret.to_vec();
        secret.extend_from_slice(classical.secret.secret_bytes());
        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key: share,
            secret: SharedSecret::from(secret),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveX25519MlKem768 {
    classical: Box<dyn ActiveKeyExchange>,
    ml_kem: ml_kem::DecapsulationKey768,
    share: Vec<u8>,
}

impl ActiveKeyExchange for ActiveX25519MlKem768 {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
        if server_share.len() != CIPHERTEXT + X25519_SHARE {
            return Err(invalid_share());
        }
        let (ciphertext, classical_share) = server_share.split_at(CIPHERTEXT);
        let ciphertext =
            ml_kem::ml_kem_768::Ciphertext::try_from(ciphertext).map_err(|_| invalid_share())?;
        let mut secret = self.ml_kem.decapsulate(&ciphertext).to_vec();
        let classical = self.classical.complete(classical_share)?;
        secret.extend_from_slice(classical.secret_bytes());
        Ok(SharedSecret::from(secret))
    }

    // A server that does not take the hybrid can answer the X25519 half of
    // this share, so a client offering both sends one X25519 key.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_client_and_server_agree_on_one_secret() {
        let client = X25519_MLKEM768.start().unwrap();
        assert_eq!(client.pub_key().len(), ENCAPSULATION_KEY + X25519_SHARE);
        let server = X25519_MLKEM768
            .start_and_complete(client.pub_key())
            .unwrap();
        assert_eq!(server.pub_key.len(), CIPHERTEXT + X25519_SHARE);
        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
        assert_eq!(client_secret.secret_bytes().len(), 64);
    }

    #[test]
    fn hybrid_shares_of_the_wrong_length_are_refused() {
        let client = X25519_MLKEM768.start().unwrap();
        assert!(
            X25519_MLKEM768
                .start_and_complete(&client.pub_key()[1..])
                .is_err()
        );
        assert!(client.complete(&[0u8; CIPHERTEXT]).is_err());
    }

    #[test]
    fn the_provider_prefers_the_hybrid() {
        assert_eq!(provider().kx_groups[0].name(), NamedGroup::X25519MLKEM768);
    }
}
