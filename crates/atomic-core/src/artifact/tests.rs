// SPDX-License-Identifier: Apache-2.0

use super::*;

fn assert_store_uses_lock(store: &LocalStore, lock: &Path) {
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock)
        .expect("open the expected lock file");
    file.try_lock().expect("take the expected lock");
    let artifact = ArtifactRef::from_digest(&"d".repeat(64)).expect("digest");
    let result = store
        .clone()
        .waiting_at_most(Duration::ZERO)
        .hold(&artifact);
    assert!(
        matches!(&result, Err(ArtifactError::Locked { path, waited })
            if path.as_path() == lock && waited.is_zero()),
        "the store did not contend at {lock:?}: {result:?}"
    );
}

#[test]
fn a_projects_store_takes_its_lock_in_private_however_it_is_opened() {
    let dir = tempfile::tempdir().expect("artifact layout fixture");
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("private")).expect("home");
    let state = crate::state::ProjectState::under(&home, &dir.path().join("project"));
    let root = state.dir().join("artifacts");
    let private = state.private_dir();
    let lock = private.join("artifacts.lock");

    let by_path = LocalStore::open(&root).expect("open by path");
    let by_project = LocalStore::for_project(&state).expect("open by project");
    assert_eq!(by_path.root(), root.as_path());
    assert_eq!(by_project.root(), root.as_path());
    assert_store_uses_lock(&by_path, &lock);
    assert_store_uses_lock(&by_project, &lock);
    assert!(!root.join("lock").exists());

    let owners = private.join("artifact-owners");
    assert_eq!(
        std::fs::read_dir(owners).expect("private owners").count(),
        2
    );
    let artifact = ArtifactRef::from_digest(&"e".repeat(64)).expect("digest");
    let hold = by_path.hold(&artifact).expect("hold");
    assert!(by_project.held().expect("held").contains(&artifact));
    let held_dir = private.join("artifact-held");
    assert_eq!(
        std::fs::read_dir(held_dir).expect("private holds").count(),
        1
    );
    assert!(!root.join("artifact-owners").exists());
    assert!(!root.join("artifact-held").exists());
    drop(hold);
    assert!(!by_project.held().expect("released").contains(&artifact));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&private)
            .expect("private")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");

        let open = home.join("private/q");
        std::fs::create_dir_all(&open).expect("q");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let result = LocalStore::open(home.join("projects/q/artifacts"));
        assert!(
            matches!(&result, Err(ArtifactError::Io { path, source })
                if path == &open && source.kind() == std::io::ErrorKind::PermissionDenied),
            "{result:?}"
        );
        let mode = std::fs::metadata(&open).expect("q").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{mode:o}");
    }

    // An artifact path shaped like project state elsewhere stays standalone.
    let elsewhere = dir.path().join("not-a-home");
    for root in [
        elsewhere.join("projects/p/artifacts"),
        dir.path().join("artifacts"),
        dir.path().join("elsewhere"),
    ] {
        let loose = LocalStore::open(&root).expect("standalone store");
        assert_store_uses_lock(&loose, &root.join("lock"));
    }
    assert!(!elsewhere.join("private").exists());
}
