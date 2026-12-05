//! The TLS provider the toolchain's registry transport also uses, and the
//! ureq configuration over it.

pub use gossamer_pkg::tls_provider::{
    X25519_MLKEM768, client_builder, install_default, provider, server_builder,
};

/// The ureq TLS configuration over [`provider`], before any roots or client
/// certificate a caller adds.
#[must_use]
pub fn ureq_tls_builder() -> ureq::tls::TlsConfigBuilder {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider())
}
