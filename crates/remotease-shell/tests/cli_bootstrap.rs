//! M7 Task 4: the managed runtime PATH prelude — shells spawned after a
//! `cli.bootstrap` install must find the managed node + CLI bins ahead of
//! (never instead of) the user's own PATH.

use std::ffi::OsString;
use std::path::Path;

#[test]
fn search_path_prepends_but_keeps_user_path() {
    let data = Path::new("/data");
    let base = std::env::join_paths([Path::new("/usr/bin"), Path::new("/home/u/bin")]).unwrap();
    let effective = remotease_shell::cli_search_path(data, Some(base.clone()));
    let dirs: Vec<_> = std::env::split_paths(&effective).collect();
    // Managed dirs lead; the user's PATH survives untouched behind them.
    #[cfg(unix)]
    assert_eq!(dirs[0], Path::new("/data/runtime/node/bin"));
    assert_eq!(
        &dirs[2..],
        &[Path::new("/usr/bin"), Path::new("/home/u/bin")]
    );
}

#[test]
fn search_path_without_base_is_just_the_prelude() {
    let effective = remotease_shell::cli_search_path(Path::new("/data"), None::<OsString>);
    let dirs: Vec<_> = std::env::split_paths(&effective).collect();
    assert_eq!(dirs.len(), 2);
    #[cfg(unix)]
    {
        assert_eq!(dirs[0], Path::new("/data/runtime/node/bin"));
        assert_eq!(dirs[1], Path::new("/data/runtime/cli/bin"));
    }
    #[cfg(not(unix))]
    {
        assert_eq!(dirs[0], Path::new("/data/runtime/node"));
        assert_eq!(dirs[1], Path::new("/data/runtime/cli"));
    }
}
