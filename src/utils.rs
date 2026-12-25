use rusoto_core::Region;
use std::fs;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};

pub fn parse_region(region: &str) -> Result<Region, String> {
    match region
        .parse::<Region>()
        .map_err(|_| format!("Invalid region: {}", region))
    {
        Ok(region) => Ok(region),
        Err(err) => Err(format!("Error parsing region: {}", err)),
    }
}

/// Creates a file readable only by the current user (on Unix), truncating or appending.
pub fn open_private(filepath: &str, append: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(filepath)
}

/// Creates the cache directory for the current user only, and removes group and
/// other access from cache files written by earlier versions.
/// The permissions of a directory that already exists are left alone.
pub fn prepare_store_dir(store_dir: &str) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(store_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(store_dir)?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_cache = name.ends_with(".txt")
                && ["parameters_", "values_", "secrets_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix));
            if is_cache && entry.metadata()?.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    Ok(())
}

/// Replaces the first line matching a predicate and exits immediately.
pub fn replace_first_matching_line(
    filepath: &str,
    line_matcher: impl Fn(&str) -> bool,
    replacement_line: &str,
) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(filepath)?;

    let mut reader = BufReader::new(&file);
    let mut current_pos: u64 = 0;
    let mut found_match = false;
    let mut line = String::new();

    while reader.read_line(&mut line)? > 0 {
        if !found_match && line_matcher(&line) {
            found_match = true;

            let mut file = reader.into_inner();
            file.seek(SeekFrom::Start(current_pos))?;

            let mut replacement = replacement_line.to_string();
            if !replacement.ends_with('\n') {
                replacement.push('\n');
            }

            file.write_all(replacement.as_bytes())?;

            if replacement.len() < line.len() {
                let padding = " ".repeat(line.len() - replacement.len());
                file.write_all(padding.as_bytes())?;
            }
            break;
        }
        current_pos += line.len() as u64;
        line.clear();
    }

    Ok(found_match)
}

/// Convenience wrapper: replaces the first line containing `search_text`.
pub fn replace_first_line_containing(
    filepath: &str,
    search_text: &str,
    replacement_line: &str,
) -> io::Result<bool> {
    replace_first_matching_line(filepath, |line| line.contains(search_text), replacement_line)
}
