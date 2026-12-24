//! Upgrading from the previous release: the settings sections it read that are gone, and a writer
//! other tests use to read the service's log.

use std::sync::Arc;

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

/// The sections the previous release read (`[prices]`, `[realtime]`) are no longer settings: a
/// file that still has one does not start the service, so nobody believes it still applies.
#[test]
fn the_previous_releases_sections_are_refused() {
    let file = "[database]\nurl = \"postgres://companion@db/companion\"\n";
    companion::config::Config::parse(file).expect("valid");
    for section in [
        "[prices]\nfile = \"/etc/companion/prices.toml\"",
        "[realtime]\nendpoint = \"ws://realtime:8000/v1/realtime\"\nmodel = \"general-chat\"",
    ] {
        let error = companion::config::Config::parse(&format!("{file}{section}\n"))
            .expect_err("refused")
            .to_string();
        assert!(error.ends_with("unknown setting"), "{error}");
    }
}
