//! TLS to the phone daemon as a phone does it: the certificate is trusted
//! because its SHA-256 fingerprint is the one already known, and for no
//! other reason. The app uses this for `hello` on loopback, with the
//! fingerprint of the certificate in the daemon's folder; the daemon's
//! tests use it as their phone.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

use super::store::{constant_time_eq, fingerprint};

/// The name in the daemon's certificate. Nothing checks it: the pin does
/// the work.
pub const SERVER_NAME: &str = "tempest-companion";

/// Accepts exactly the certificate with this fingerprint. The chain, the
/// name and the dates are not looked at; the handshake's signature is,
/// so the peer must hold the certificate's key.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let theirs = fingerprint(end_entity.as_ref());
        if constant_time_eq(theirs.as_bytes(), self.fingerprint.as_bytes()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the certificate is not the pinned one".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("only TLS 1.3 is spoken".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// A TLS 1.3 client that accepts only the certificate with `fingerprint`
/// (64 lowercase hex characters).
pub fn pinned_client(fingerprint: &str) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pinned =
        Pinned { fingerprint: fingerprint.to_ascii_lowercase(), provider: provider.clone() };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| error.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

pub fn server_name() -> ServerName<'static> {
    ServerName::try_from(SERVER_NAME).expect("a valid name")
}

/// Send `request` to `127.0.0.1:port` over pinned TLS and read the reply
/// until the other side closes (at most 64 KiB).
pub fn exchange(
    port: u16,
    fingerprint: &str,
    request: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut tcp = TcpStream::connect_timeout(&address, timeout).map_err(|error| {
        if error.kind() == std::io::ErrorKind::ConnectionRefused {
            format!("nothing is listening on 127.0.0.1:{port}")
        } else {
            format!("127.0.0.1:{port}: {error}")
        }
    })?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let other = || format!("something other than this Tempest's phone daemon is on port {port}");
    let mut connection = rustls::ClientConnection::new(pinned_client(fingerprint)?, server_name())
        .map_err(|error| error.to_string())?;
    let mut stream = rustls::Stream::new(&mut connection, &mut tcp);
    stream.write_all(request).map_err(|_| other())?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                reply.extend_from_slice(&chunk[..count]);
                if reply.len() > 64 * 1024 {
                    break;
                }
            }
            // Closed without TLS's goodbye: what arrived is what there is.
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) if !reply.is_empty() => break,
            Err(_) => return Err(other()),
        }
    }
    Ok(reply)
}
