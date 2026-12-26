//! For `build.rs`: only the migrations that `migrations/CHECKSUMS` lists may be built in.
//! `sqlx::migrate!` takes every `.sql` file of the directory. Sources unpacked over those of 2026 still
//! hold the 23 migrations of 2026, and such a program cannot create a database (D221).

use std::io;
use std::path::Path;

/// The `.sql` files in `dir` that `CHECKSUMS` does not list, sorted. None without the directory (a
/// cargo-chef dependency layer).
pub fn unlisted(dir: &Path) -> io::Result<Vec<String>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let sums = std::fs::read_to_string(dir.join("CHECKSUMS"))?;
    let listed: Vec<&str> = sums
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .collect();
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && !listed.contains(&name.as_str()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_migration_of_2026_is_found() {
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        assert_eq!(unlisted(&real).unwrap(), Vec::<String>::new());

        let dir = std::env::temp_dir().join(format!("magnetar-schema-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(real.join("CHECKSUMS"), dir.join("CHECKSUMS")).unwrap();
        for name in [
            "20270101000000_schema.sql",
            "20261025000000_init.sql",
            "README",
        ] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let found = unlisted(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, ["20261025000000_init.sql"]);
        assert!(unlisted(&dir).unwrap().is_empty());
    }
}
