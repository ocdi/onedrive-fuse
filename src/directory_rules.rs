//! Directory policy shared by the mount and the desktop settings editor.
use anyhow::{Result, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::Path;

pub const DEVELOPER_NAMES: [&str; 5] = [".git", "node_modules", ".venv", "__pycache__", "target"];

pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

pub fn validate_names(names: &[String]) -> Result<()> {
    ensure!(
        names.iter().all(|name| valid_name(name)),
        "Enter directory names only, without paths, . or .."
    );
    Ok(())
}

pub fn patterns(file: Option<&Path>) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new("/");
    if let Some(file) = file {
        ensure!(file.is_file(), "Choose a regular ignore file.");
        for line in std::fs::read_to_string(file)?.lines() {
            builder.add_line(None, line)?;
        }
    }
    Ok(builder.build()?)
}
