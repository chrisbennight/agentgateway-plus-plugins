//! Upgrading from the previous release while it still runs: the settings sections it reads are
//! accepted and ignored with a warning, so every instance can be upgraded before they are removed.

use std::sync::Arc;

use crate::support::Database;

/// A writer that keeps what the service logs, for a test to read.
#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    pub(crate) fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// During a rolling upgrade the settings file still holds the sections the previous release
/// reads (`[prices]`, `[realtime]`). This release starts with them, ignores them, and warns about
/// each by name, so the sections can be removed once every instance runs this release.
#[tokio::test(flavor = "current_thread")]
async fn the_previous_releases_sections_are_ignored_with_a_warning() {
    let database = Database::migrated().await;
    let settings = crate::support::config_with(
        &database.url,
        "[prices]\nfile = \"/etc/companion/prices.toml\"\n\n\
         [realtime]\nendpoint = \"ws://realtime:8000/v1/realtime\"\nmodel = \"general-chat\"\n\
         provider = \"custom\"\nmax_seconds = 60\n",
    );
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(settings, async {
        let _ = stopped.await;
    })
    .await
    .expect("starts with the old sections");
    drop(guard);
    crate::support::wait_until_ready(&started).await;
    let logged = captured.text();
    for section in ["[prices]", "[realtime]"] {
        assert!(
            logged.contains(&format!("the {section} settings section is ignored"))
                && logged.contains("remove it once every instance runs this version"),
            "{section} warning missing from:\n{logged}"
        );
    }
    stop.send(()).expect("running");
    started
        .finished
        .await
        .expect("task")
        .expect("stopped cleanly");
}
