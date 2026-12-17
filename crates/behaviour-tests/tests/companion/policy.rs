use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use cedar_pdp::authzen::Metadata;
use cedar_pdp::http::{AppState, router};
use cedar_pdp::policy::PolicyStore;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// The repository's root directory.
fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The Cedar policy service, serving the example policies on a loopback port.
pub(crate) struct PolicyService {
    pub(crate) address: SocketAddr,
    pub(crate) version: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl PolicyService {
    pub(crate) async fn start() -> Self {
        let examples = repository().join("examples/cedar");
        let store = PolicyStore::load(
            &examples.join("schema.cedarschema"),
            &examples.join("policies"),
        )
        .expect("the example policies load");
        let version = store.version().to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let state = Arc::new(AppState::new(
            store,
            Metadata::new(&format!("http://{address}")).expect("metadata"),
        ));
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            axum::serve(listener, router(state))
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .expect("the policy service serves");
        });
        Self {
            address,
            version,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// Stops the service and waits until its connections are closed, so nothing answers on its
    /// address any more.
    pub(crate) async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.expect("the policy service stopped");
        }
    }
}
