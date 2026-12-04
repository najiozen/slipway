//! Unit tests wired into lib.rs so private, pure helpers need no public API.
//! No network, credentials, Git, Tauri runtime, or agent processes are used.

use crate::{model::*, prompts, rules};
use serde_json::{json, Value};

mod golden;
mod golden_generic;
mod parsing;
mod support;

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    serde_json::from_slice(
        &std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// Explicit model inputs, not a replacement implementation of fetch_issues.
fn issue(id: &str, kind: &str, summary: &str) -> Issue {
    Issue {
        id: id.into(),
        kind: kind.into(),
        summary: summary.into(),
        description: "  Kabul ölçütleri:\n- Bağlantı kopyalanır.\n- Yetkisiz erişim 403 döner.  "
            .into(),
        project: "ABC".into(),
        state: "Open".into(),
        url: format!("https://youtrack.example.test/issue/{id}"),
        updated: 1_795_166_000_000,
        ..Issue::default()
    }
}
