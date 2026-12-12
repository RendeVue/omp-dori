use super::*;
use private::tests::{grant_world_read, scratch};

fn identity() -> WorkspaceIdentity {
    WorkspaceIdentity {
        key: "lane".into(),
        token: "0123456789abcdef0123456789abcdef".into(),
    }
}

#[test]
fn windows_reservation_requires_the_original_private_root_and_a_valid_name() {
    let dir = scratch("workspace-root");
    let root = dir.canonicalize().unwrap().join("worker");
    private::create_private_dir(&root).unwrap();
    let id = root_id(&root).unwrap();
    let mut lane = identity();
    assert!(resolve(&root, &lane, None).is_err());
    for key in ["con", "aux.log", "lane.", "..", r"lane\other"] {
        lane.key = key.into();
        assert!(resolve(&root, &lane, Some(&id)).is_err(), "{key}");
    }
    lane = identity();
    lane.token.make_ascii_uppercase();
    assert!(resolve(&root, &lane, Some(&id)).is_err());
    assert!(!root.join(LANES).exists());
    let old = root.with_file_name("old");
    fs::rename(&root, &old).unwrap();
    private::create_private_dir(&root).unwrap();
    assert!(resolve(&root, &identity(), Some(&id)).is_err());
    private::create_atomic(
        &root.join(ROOT_RECEIPT),
        &fs::read(old.join(ROOT_RECEIPT)).unwrap(),
    )
    .unwrap();
    assert!(resolve(&root, &identity(), Some(&id)).is_err());
    assert!(!root.join(LANES).exists());
    grant_world_read(&old);
    assert!(check_support(&old).is_err());
    assert!(root_id(&old).is_err());
}

#[test]
fn windows_launch_pins_every_component_and_refuses_a_copied_stream() {
    let dir = scratch("workspace-launch");
    let root = dir.canonicalize().unwrap();
    let id = root_id(&root).unwrap();
    let lane = identity();
    let cwd = resolve(&root, &lane, Some(&id)).unwrap().cwd;
    assert!(fs::read_dir(&cwd).unwrap().next().is_none());
    let mut guard = open_verified(&root, &lane, &cwd).unwrap();
    for path in cwd.ancestors().take(4) {
        assert!(fs::rename(path, path.with_file_name("moved")).is_err());
    }
    guard.launched();
    private::write_atomic(&cwd.join("proof"), b"published").unwrap();
    assert!(fs::rename(&cwd, cwd.with_file_name("moved")).is_err());
    assert!(open_verified(&root, &lane, &cwd.with_file_name("WORK")).is_err());
    let mut other = lane.clone();
    other.token = "a".repeat(TOKEN_LEN);
    assert!(resolve(&root, &other, Some(&id)).is_err());
    drop(guard);
    fs::rename(&cwd, cwd.with_file_name("saved")).unwrap();
    let junction = std::process::Command::new("cmd.exe")
        .args([
            "/D",
            "/C",
            "mklink",
            "/J",
            r"lanes\lane\work",
            r"lanes\lane\saved",
        ])
        .current_dir(&*dir)
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    assert!(open_verified(&root, &lane, &cwd).is_err());
    fs::remove_dir(&cwd).unwrap();
    private::create_private_dir(&cwd).unwrap();
    private::workspace_stream(&cwd, true)
        .unwrap()
        .write_all(lane.token.as_bytes())
        .unwrap();
    assert!(open_verified(&root, &lane, &cwd).is_err());
    assert!(resolve(&root, &lane, Some(&id)).is_err());
}

#[test]
fn windows_publication_preserves_collisions_and_reuses_only_verified_stages() {
    let dir = scratch("workspace-stage");
    let root = dir.canonicalize().unwrap();
    let id = root_id(&root).unwrap();
    let lane = identity();
    let destination = root.join(LANES).join(&lane.key);
    private::ensure_private_dir(&destination).unwrap();
    let sentinel = destination.join("retained");
    fs::write(&sentinel, b"unrelated").unwrap();
    assert!(publish(&root, &destination, &lane, &id).is_err());
    assert_eq!(fs::read(&sentinel).unwrap(), b"unrelated");
    let stage = root.join(STAGING).join(&lane.token);
    let unverified = stage.join(WORK).join("unexpected");
    fs::write(&unverified, b"keep").unwrap();
    fs::rename(&destination, root.join("saved")).unwrap();
    assert!(resolve(&root, &lane, Some(&id)).is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read(&unverified).unwrap(), b"keep");
    fs::remove_file(unverified).unwrap();
    let cwd = resolve(&root, &lane, Some(&id)).unwrap().cwd;
    assert!(!stage.exists());
    grant_world_read(&destination.join(RECEIPT));
    assert!(open_verified(&root, &lane, &cwd).is_err());
}

#[test]
fn windows_evidence_rejects_junctions_hardlinks_and_ambiguous_paths() {
    let dir = scratch("workspace-evidence");
    let root = dir.canonicalize().unwrap();
    let id = root_id(&root).unwrap();
    let lane = identity();
    let cwd = resolve(&root, &lane, Some(&id)).unwrap().cwd;
    let outside = root.join("secret");
    fs::write(&outside, b"outside").unwrap();
    fs::hard_link(&outside, cwd.join("linked")).unwrap();
    fs::write(cwd.join("evidence"), b"inside").unwrap();
    let junction = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J", r"lanes\lane\work\redirect", "."])
        .current_dir(&*dir)
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    let guard = open_verified(&root, &lane, &cwd).unwrap();
    for path in [
        r"redirect\secret",
        r"..\..\.workspace-root",
        "linked",
        "evidence:stream",
        "evidence.",
        "EVIDENCE",
        "nul",
        r"\evidence",
        "C:evidence",
    ] {
        assert!(guard.open_file(Path::new(path)).is_err(), "{path}");
    }
    assert!(guard.open_file(&outside).is_err());
    let (mut file, _) = guard.open_file(&cwd.join("evidence")).unwrap();
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "inside");
    fs::remove_dir(cwd.join("redirect")).unwrap();
}
