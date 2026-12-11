//! The backup repository: SQLite's own copy of a database file and the
//! image's proof. The backup module owns directories, naming and the
//! report; this module touches nothing but SQLite.

use std::path::Path;

/// SQLite's own online copy: `VACUUM INTO` takes one consistent read of
/// the source and writes a fresh file, which the target must not
/// already hold. The source may be any database file — the store's
/// own path or one handed in by the caller.
pub(crate) fn vacuum_into(source: &Path, image: &Path) -> Result<(), String> {
    let target = image
        .to_str()
        .ok_or_else(|| "The backup path is not valid UTF-8.".to_owned())?;
    let connection = rusqlite::Connection::open(source).map_err(|error| error.to_string())?;
    connection
        .execute("VACUUM INTO ?1", [target])
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// The image must prove itself: an archive that does not open clean is
/// reported as an error, never as a finished backup.
pub(crate) fn verify_image(image: &Path) -> Result<String, String> {
    let connection =
        rusqlite::Connection::open_with_flags(image, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
    let outcome: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if outcome != "ok" {
        return Err(format!(
            "The openbutler.db image failed its integrity check: {outcome}"
        ));
    }
    Ok(outcome)
}
