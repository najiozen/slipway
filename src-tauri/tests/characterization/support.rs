use std::{fs, io, path::Path};

/// Compare bytes without trimming, newline conversion, or Unicode normalization.
/// Missing files bootstrap automatically; SLIPWAY_BLESS=1 refreshes existing files.
pub(super) fn golden(name: &str, actual: impl AsRef<[u8]>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/golden")
        .join(name);
    compare_or_write(
        &path,
        actual.as_ref(),
        crate::rules::branded_var("BLESS", |k| std::env::var(k).ok()).as_deref() == Some("1"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
}

fn compare_or_write(path: &Path, actual: &[u8], bless: bool) -> Result<(), String> {
    let expected = match fs::read(path) {
        Ok(bytes) if !bless => bytes,
        Ok(_) => return write(path, actual),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return write(path, actual),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if expected == actual {
        return Ok(());
    }
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(a, b)| a != b)
        .unwrap_or(expected.len().min(actual.len()));
    Err(format!(
        "{}: golden mismatch at byte {offset} (expected {} bytes, actual {} bytes). Review the change; refresh with SLIPWAY_BLESS=1 cargo test --lib --offline characterization",
        path.display(), expected.len(), actual.len()
    ))
}

fn write(path: &Path, actual: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::write(path, actual).map_err(|e| format!("{}: {e}", path.display()))
}

fn temp() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("slipway-golden-helper-{}", uuid::Uuid::new_v4()))
}

#[test]
fn missing_golden_is_written_and_then_compared() {
    let dir = temp();
    let path = dir.join("nested/first.txt");
    compare_or_write(&path, "Türkçe\n".as_bytes(), false).unwrap();
    assert_eq!(fs::read(&path).unwrap(), "Türkçe\n".as_bytes());
    compare_or_write(&path, "Türkçe\n".as_bytes(), false).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn blessing_replaces_existing_bytes() {
    let dir = temp();
    let path = dir.join("existing.txt");
    compare_or_write(&path, b"old\r\n", false).unwrap();
    compare_or_write(&path, b"new\n", true).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new\n");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mismatches_preserve_file_and_detect_every_byte() {
    let dir = temp();
    let path = dir.join("exact.txt");
    let original = " ş\r\n".as_bytes();
    compare_or_write(&path, original, false).unwrap();
    for changed in ["ş\r\n", " ş\n", " ş\r", " s\r\n", " ş\r\n\n"] {
        let error = compare_or_write(&path, changed.as_bytes(), false).unwrap_err();
        assert!(error.contains("golden mismatch at byte"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    fs::remove_dir_all(dir).unwrap();
}
