//! A connection of which some bytes were read already.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Replays the bytes that were read, then goes on with the connection. So oproxy can
/// look at how a tunnel starts and still hand on all of it.
pub struct PrefixedIo<IO> {
    prefix: Vec<u8>,
    pos: usize,
    inner: IO,
}

impl<IO> PrefixedIo<IO> {
    pub fn new(prefix: Vec<u8>, inner: IO) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for PrefixedIo<IO> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.remaining());
            let start = self.pos;
            buf.put_slice(&self.prefix[start..start + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<IO> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn prefixed_io_replays_prefix_then_inner() {
        // The peeked first byte(s) must be replayed ahead of the rest of the
        // stream so the downstream tunnel/MITM sees the complete handshake.
        let inner: &[u8] = b"GET / HTTP/1.1\r\n";
        let mut s = PrefixedIo::new(vec![0x16, 0x03], inner);
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        assert_eq!(&out[..2], &[0x16, 0x03], "prefix replayed first");
        assert_eq!(&out[2..], inner, "inner bytes follow intact");
    }

    #[tokio::test]
    async fn prefixed_io_empty_prefix_is_passthrough() {
        let inner: &[u8] = b"hello";
        let mut s = PrefixedIo::new(Vec::new(), inner);
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        assert_eq!(&out, inner);
    }

    // Reproduces the MITM CONNECT path: peek the first byte of a TLS ClientHello,
    // then complete a real rustls handshake through PrefixedIo. Guards against the
    // wrapper corrupting the TLS stream.
    #[tokio::test]
    async fn prefixed_io_completes_a_real_tls_handshake() {
        use tokio::io::AsyncWriteExt;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        crate::transport::tls::install_default_crypto_provider();

        let params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("params");
        let key = rcgen::KeyPair::generate().expect("key");
        let cert = params.self_signed(&key).expect("cert");
        let cert_der = rustls::pki_types::CertificateDer::from(cert.der().to_vec());
        let key_der: rustls::pki_types::PrivateKeyDer<'static> =
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into();

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server cfg");
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(std::sync::Arc::new(client_config));

        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);

        let server = tokio::spawn(async move {
            let mut first = [0u8; 1];
            server_io.read_exact(&mut first).await.expect("peek byte");
            assert_eq!(
                first[0], 0x16,
                "ClientHello begins with a TLS handshake record"
            );
            let prefixed = PrefixedIo::new(first.to_vec(), server_io);
            let mut tls = acceptor.accept(prefixed).await.expect("server handshake");
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.expect("read app data");
            tls.write_all(&buf).await.expect("echo");
            tls.flush().await.expect("flush");
        });

        let domain = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = connector
            .connect(domain, client_io)
            .await
            .expect("client handshake");
        tls.write_all(b"ping").await.unwrap();
        tls.flush().await.unwrap();
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping", "app data survives the prefixed handshake");
        server.await.unwrap();
    }
}
