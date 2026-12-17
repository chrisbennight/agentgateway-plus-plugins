//! Terminate HTTPS in front of the local tickets server. The gateway verifies
//! a fresh certificate and hostname before sending the stored key.

use std::sync::Arc;

use behaviour_tests::{HOST_FROM_GATEWAY, address_from_gateway};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, rustls};

pub(super) struct Listener {
    pub url: String,
    pub certificate: String,
    _tasks: JoinSet<()>,
}

impl Listener {
    pub async fn start(port: u16) -> Self {
        let pair = rcgen::generate_simple_self_signed([HOST_FROM_GATEWAY.to_owned()])
            .expect("test certificate");
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![pair.cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der())
                    .into(),
            )
            .expect("test TLS configuration");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind(("0.0.0.0", 0))
            .await
            .expect("test listener");
        let address = address_from_gateway(listener.local_addr().expect("local address").port());
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    // An error closes the connection and the gateway call fails.
                    let mut stream = acceptor.accept(socket).await?;
                    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
                    tokio::io::copy_bidirectional(&mut stream, &mut upstream).await
                });
            }
        });
        Self {
            url: format!("https://{address}/mcp"),
            certificate: pair.cert.pem(),
            _tasks: tasks,
        }
    }
}
