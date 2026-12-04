//! A diagnostic sink that collects stderr, shared by the unit and
//! integration tests.

use sley_core::diagnostics::{DiagnosticSink, DiagnosticStream};
use std::io;
use std::sync::{Arc, Mutex};

/// Collects stderr diagnostics, one entry per emitted line.
#[derive(Clone, Default)]
pub struct Stderr(pub Arc<Mutex<Vec<String>>>);

impl DiagnosticSink for Stderr {
    fn write(&self, stream: DiagnosticStream, bytes: &[u8]) -> io::Result<()> {
        if stream == DiagnosticStream::Stderr {
            let mut lines = self.0.lock().expect("diagnostic lines");
            lines.extend(String::from_utf8_lossy(bytes).lines().map(str::to_owned));
        }
        Ok(())
    }
}
