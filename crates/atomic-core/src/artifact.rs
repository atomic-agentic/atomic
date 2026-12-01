// SPDX-License-Identifier: Apache-2.0

//! The artifact store and its project-private layout.

pub mod files;

pub use atomic_artifact::{
    ArtifactError, ArtifactRef, ArtifactStore, Grace, Hold, LOCK_WAIT, MIN_GRACE, Manifest,
    Provenance, Refreshed, STAGING_GRACE, Staged, Swept,
};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A local artifact store with Atomic's project-state path policy.
#[derive(Clone)]
pub struct LocalStore(atomic_artifact::LocalStore);

impl std::fmt::Debug for LocalStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, formatter)
    }
}

impl LocalStore {
    /// A store rooted at `root`, creating its directories. A project's store
    /// in an atomic home, `<home>/projects/<id>/artifacts`, takes the same
    /// lock as [`Self::for_project`], `<home>/private/<id>/artifacts.lock`:
    /// `<home>` is an atomic home when it is the configured one or already has
    /// its `private/`. The project's private directory is made, readable by
    /// its owner only, when it is not there; one that is there and readable
    /// by others is refused, never changed. Any other store keeps its lock
    /// file in `root`.
    ///
    /// Dead stores' old staging files are removed when the store opens.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, ArtifactError> {
        let root = root.into();
        let lock = match project_private(&root) {
            Some(private) => {
                own_private_dir(&private)?;
                private.join("artifacts.lock")
            }
            None => root.join("lock"),
        };
        atomic_artifact::LocalStore::open(root, lock).map(Self)
    }

    /// The project's store, `<state>/artifacts`, with its lock file in the
    /// project's private directory, which atoms' commands cannot open.
    pub fn for_project(state: &crate::state::ProjectState) -> Result<Self, ArtifactError> {
        atomic_artifact::LocalStore::open(
            state.dir().join("artifacts"),
            state.private_dir().join("artifacts.lock"),
        )
        .map(Self)
    }

    /// The directory holding this store's artifacts.
    pub fn root(&self) -> &Path {
        self.0.root()
    }

    /// Every blob the store holds, by digest.
    pub fn stored(&self) -> Result<BTreeSet<ArtifactRef>, ArtifactError> {
        self.0.stored()
    }

    /// Artifacts held by live stores.
    pub fn held(&self) -> Result<BTreeSet<ArtifactRef>, ArtifactError> {
        self.0.held()
    }

    /// Mark a blob as recently written, if it is present and can be locked.
    pub fn refresh(&self, artifact: &ArtifactRef) -> Result<Refreshed, ArtifactError> {
        self.0.refresh(artifact)
    }

    /// How long a write or a sweep waits for the store's lock.
    pub fn lock_wait(&self) -> Duration {
        self.0.lock_wait()
    }

    /// The same store, waiting at most `wait` for its lock.
    pub fn waiting_at_most(self, wait: Duration) -> Self {
        Self(self.0.waiting_at_most(wait))
    }

    /// Sweep old, unheld blobs absent from `keep` as of `read_at`.
    pub fn sweep(
        &self,
        keep: &BTreeSet<ArtifactRef>,
        grace: Grace,
        read_at: SystemTime,
    ) -> Result<Swept, ArtifactError> {
        self.0.sweep(keep, grace, read_at)
    }
}

impl ArtifactStore for LocalStore {
    fn lock_wait(&self) -> Duration {
        self.0.lock_wait()
    }

    fn stage(&self, content: &mut dyn Read) -> Result<Staged, ArtifactError> {
        self.0.stage(content)
    }

    fn commit(
        &self,
        staged: Staged,
        provenance: &[Provenance],
    ) -> Result<Vec<Manifest>, ArtifactError> {
        self.0.commit(staged, provenance)
    }

    fn discard(&self, staged: Staged) {
        self.0.discard(staged);
    }

    fn hold(&self, artifact: &ArtifactRef) -> Result<Hold, ArtifactError> {
        self.0.hold(artifact)
    }

    fn contains(&self, artifact: &ArtifactRef) -> Result<bool, ArtifactError> {
        self.0.contains(artifact)
    }

    fn open(&self, artifact: &ArtifactRef) -> Result<Box<dyn Read + Send>, ArtifactError> {
        self.0.open(artifact)
    }

    fn manifests(&self, artifact: &ArtifactRef) -> Result<Vec<Manifest>, ArtifactError> {
        self.0.manifests(artifact)
    }
}

impl atomic_schema::artifact::ArtifactLookup for LocalStore {
    fn media_types(&self, artifact: &ArtifactRef) -> Option<Vec<String>> {
        atomic_schema::artifact::ArtifactLookup::media_types(&self.0, artifact)
    }
}

/// The private directory of the project whose store is `root`, when `root`
/// is a project's store in an atomic home: `<home>/projects/<id>/artifacts`
/// has `<home>/private/<id>`. A home is the configured one, or one that
/// already has its `private/`.
fn project_private(root: &Path) -> Option<PathBuf> {
    if root.file_name()? != "artifacts" {
        return None;
    }
    let state = root.parent()?;
    let projects = state.parent()?;
    if projects.file_name()? != "projects" {
        return None;
    }
    let home = projects.parent()?;
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    let configured = crate::state::base_dir().is_ok_and(|b| real(&b) == real(home));
    if !configured && !home.join("private").is_dir() {
        return None;
    }
    Some(home.join("private").join(state.file_name()?))
}

/// Make `dir`, readable by its owner only, if it is not there; refuse one
/// that is there but is not a directory, or that others may read or enter.
/// An existing directory is never changed.
fn own_private_dir(dir: &Path) -> Result<(), ArtifactError> {
    let at_dir = |source| ArtifactError::Io {
        path: dir.to_owned(),
        source,
    };
    let refuse = |why: String| {
        at_dir(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            why,
        ))
    };
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir).map_err(at_dir)
        }
        Err(e) => Err(at_dir(e)),
        Ok(meta) if !meta.is_dir() => Err(refuse(
            "the project's private directory is not a directory; the store's lock is not \
             kept there"
                .into(),
        )),
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode();
                if mode & 0o077 != 0 {
                    return Err(refuse(format!(
                        "the project's private directory is open to others (mode {:o}); the \
                         store's lock is not kept there",
                        mode & 0o777
                    )));
                }
            }
            #[cfg(not(unix))]
            let _ = meta;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
