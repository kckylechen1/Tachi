use super::*;
use std::cell::RefCell;
use std::os::unix::fs::symlink;

thread_local! {
    static PROBES: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

#[test]
fn background_path_refuses_protected_parent_link_before_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let home = root.join("home");
    let home_alias = root.join("home-link");
    let protected = home.join("Documents");
    let repo = home.join("repo");
    let app = home.join("custom-home");
    let app_link = root.join("app-link");
    for dir in [
        &protected,
        &repo,
        &app,
        &home.join("DesktopBackup"),
        &repo.join("Documents"),
        &home.join(r"Documents\subdir"),
    ] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("db"), b"").unwrap();
    }
    symlink(&app, &app_link).unwrap();
    symlink(&home, &home_alias).unwrap();
    let mut guard = BackgroundPaths::with_home(&app_link, home_alias.clone(), true).unwrap();
    guard.probe = Some(|path| PROBES.with_borrow_mut(|v| v.push(path.into())));
    for (name, target) in [("sensitive", &protected), ("safe", &repo)] {
        let abs = root.join(format!("{name}-absolute"));
        let hop = root.join(format!("{name}-hop"));
        let relative = root.join(format!("{name}-relative"));
        symlink(target, &abs).unwrap();
        symlink(target.strip_prefix(&root).unwrap(), &hop).unwrap();
        symlink(hop.file_name().unwrap(), &relative).unwrap();
        for link in [abs, relative] {
            let result = guard.db(&link.join("db"));
            if target == &protected {
                assert!(matches!(result, Err(Error::Protected(_))), "{result:?}");
            } else {
                assert_eq!(result.unwrap().path, repo.join("db"));
            }
        }
    }
    for path in [
        home.join("Documents/../repo/db"),
        home_alias.join("documents/db"),
        Path::new("/System/Volumes/Data")
            .join(protected.strip_prefix("/").unwrap())
            .join("db"),
        PathBuf::from("/private/VOLUMES/somewhere/db"),
        PathBuf::from("/System/Volumes/Data/Volumes/share/db"),
    ] {
        assert!(
            matches!(guard.db(&path), Err(Error::Protected(_))),
            "{}",
            path.display()
        );
    }
    PROBES.with_borrow(|log| {
        assert!(log.iter().any(|p| p == &repo.join("db")));
        assert!(
            log.iter()
                .all(|p| !protected_background_path(p, Some(&home))
                    && !protected_background_path(p, Some(&home_alias))),
            "{log:?}"
        );
    });
    for path in [
        home.join("DesktopBackup/db"),
        repo.join("Documents/db"),
        home.join(r"Documents\subdir/db"),
        app_link.join("db"),
    ] {
        assert!(guard.db(&path).is_ok(), "{}", path.display());
    }
    let no_tcc = BackgroundPaths::with_home(&app_link, home, false).unwrap();
    assert!(no_tcc.db(&protected.join("db")).is_ok());
}

#[test]
fn background_path_expands_parent_before_dotdot_and_rejects_broken_links() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let guard = BackgroundPaths::new(&root).unwrap();
    let nested = root.join("outer/nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(root.join("outer/db"), b"").unwrap();
    symlink("outer/nested", root.join("link")).unwrap();
    assert_eq!(
        guard.db(&root.join("link/../db")).unwrap().path,
        root.join("outer/db")
    );
    symlink("absent", root.join("broken")).unwrap();
    assert!(matches!(
        guard.db(&root.join("broken/db")),
        Err(Error::BrokenLink(_))
    ));
    assert!(matches!(
        guard.db(&root.join("link/missing")),
        Err(Error::Missing(_))
    ));
    symlink("cycle", root.join("cycle")).unwrap();
    assert!(matches!(
        guard.db(&root.join("cycle")),
        Err(Error::LinkLimit(_))
    ));
    assert!(matches!(
        guard.db(Path::new("outer/db")),
        Err(Error::Relative(_))
    ));
    assert!(matches!(guard.db(&nested), Err(Error::FileType(_))));
    assert!(matches!(
        guard.db(&root.join("outer/db/.")),
        Err(Error::FileType(_))
    ));
}

#[test]
fn background_path_poke_requires_actual_app_root_and_direct_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let app = root.join("state");
    let link = root.join("state-alias");
    let opaque = root.join("plain");
    let sandbox = Path::new("runs/poke_20261207T010203Z_deadbeef/sandbox");
    fs::create_dir_all(app.join(sandbox)).unwrap();
    fs::write(app.join(sandbox).join("db"), b"").unwrap();
    symlink(&app, &link).unwrap();
    symlink(app.join(sandbox), &opaque).unwrap();
    let guard = BackgroundPaths::new(&link).unwrap();
    for path in [app.join(sandbox), link.join(sandbox), opaque] {
        assert!(matches!(guard.db(&path.join("db")), Err(Error::Poke(_))));
    }
    for safe in [
        root.join(".tachi").join(sandbox),
        app.join("runs/poke_20261207T010203Z_deadbeef/repo/sandbox"),
        app.join("runs/poke_20261207T010203Z_DEADBEEF/sandbox"),
        app.join("runs/poke_reports/repo/sandbox"),
    ] {
        fs::create_dir_all(&safe).unwrap();
        fs::write(safe.join("db"), b"").unwrap();
        assert!(guard.db(&safe.join("db")).is_ok());
    }
    symlink("missing-root", root.join("unresolved")).unwrap();
    assert!(matches!(
        BackgroundPaths::new(&root.join("unresolved")),
        Err(Error::BrokenLink(_))
    ));
}
