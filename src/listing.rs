//! The repositories that may be shown: `--repository-list`'s, or all of them.

use std::{
    collections::BTreeSet,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use tracing::error;

/// Paths relative to the scan path.
pub type Listed = Arc<BTreeSet<String>>;

/// The repository list, read again whenever the file changes. Every request
/// asks it, so a repository taken off the list is gone at once, not when the
/// indexer next gets to it (minutes, while it's busy with a big one).
#[derive(Debug, Default)]
pub struct RepositoryListing {
    path: Option<PathBuf>,
    cache: Mutex<Option<(Stamp, Listed)>>,
}

/// Inode, modification time and size: a file replaced or written to has
/// another.
type Stamp = (u64, i64, i64, u64);

impl RepositoryListing {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            cache: Mutex::default(),
        }
    }

    /// The list, or `None` if there isn't one and everything may be shown. If
    /// the file can't be read, what it last said; an error if it never could.
    pub fn current(&self) -> io::Result<Option<Listed>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);

        match read(path, cache.as_ref()) {
            Ok(None) => {}
            Ok(Some(read)) => *cache = Some(read),
            Err(error) => {
                error!(%error, "Failed to read repository list {}", path.display());
                if cache.is_none() {
                    return Err(error);
                }
            }
        }

        Ok(cache.as_ref().map(|(_, listed)| listed.clone()))
    }

    /// Whether this repository may be shown. Not if the list can't be read.
    pub fn allows(&self, repository: &Path) -> bool {
        self.current().is_ok_and(|listed| {
            listed.is_none_or(|listed| repository.to_str().is_some_and(|v| listed.contains(v)))
        })
    }

    /// Whether there is a list and this repository is on it.
    pub fn names(&self, repository: &Path) -> bool {
        self.path.is_some() && self.allows(repository)
    }
}

/// The list, unless it's still the cached one.
fn read(path: &Path, cached: Option<&(Stamp, Listed)>) -> io::Result<Option<(Stamp, Listed)>> {
    let metadata = std::fs::metadata(path)?;
    let stamp = (
        metadata.ino(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.len(),
    );
    if cached.is_some_and(|(cached, _)| *cached == stamp) {
        return Ok(None);
    }

    let listed = std::fs::read_to_string(path)?
        .lines()
        .map(|line| line.trim().trim_matches('/'))
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    Ok(Some((stamp, Arc::new(listed))))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::RepositoryListing;

    #[test]
    fn no_list_allows_everything() {
        let listing = RepositoryListing::new(None);

        assert!(listing.allows(Path::new("a/b.git")));
        assert!(!listing.names(Path::new("a/b.git")));
    }

    #[test]
    fn follows_the_file_and_outlives_it() {
        let dir = std::env::temp_dir().join(format!("qrgit-listing-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("list");
        let replace = |content: &str| {
            std::fs::write(dir.join("new"), content).unwrap();
            std::fs::rename(dir.join("new"), &path).unwrap();
        };
        let listing = RepositoryListing::new(Some(path.clone()));
        let (a, b) = (Path::new("x/a.git"), Path::new("x/b.git"));

        // Never read: nothing may be shown, and nobody may think it's empty.
        assert!(!listing.allows(a));
        assert!(listing.current().is_err());

        replace("x/a.git\n\n x/b.git/ \n");
        assert!(listing.allows(a) && listing.allows(b) && listing.names(b));
        assert!(!listing.allows(Path::new("x/a")));

        replace("x/b.git\n");
        assert!(!listing.allows(a));
        assert!(listing.allows(b));

        std::fs::remove_file(&path).unwrap();
        assert!(!listing.allows(a));
        assert!(listing.allows(b));

        std::fs::remove_dir_all(dir).unwrap();
    }
}
