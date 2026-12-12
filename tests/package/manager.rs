//! A sandboxed manager executable for the Windows update tests, built with rustc.
//! Remove the installed image before replacement, so a still-mapped file fails the test.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let root = std::env::current_dir().unwrap();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (dir, spec) = match args.as_slice() {
        [cli, install, global, flag, prefix, spec]
            if install == "install" && global == "--global" && flag == "--prefix" =>
        {
            let prefix = PathBuf::from(prefix);
            assert_eq!(prefix, root.join("npm & tools"));
            assert_eq!(
                PathBuf::from(cli),
                prefix.join("node_modules/npm/bin/npm-cli.js")
            );
            (prefix.join("node_modules/cataly/node_modules"), spec)
        }
        [add, global, spec] if add == "add" && global == "--global" => {
            let home = PathBuf::from(std::env::var_os("BUN_INSTALL").unwrap());
            assert_eq!(home, root.join("Bun & tools"));
            (home.join("install/global/node_modules"), spec)
        }
        _ => panic!("unexpected arguments: {args:?}"),
    };
    let version = spec.strip_prefix("cataly@").unwrap();
    assert!(version.bytes().all(|c| c.is_ascii_digit() || c == b'.'));
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("manager.log"))
        .unwrap();
    writeln!(log, "{version}").unwrap();
    if root.join("fail").exists() {
        eprintln!("registry unavailable");
        std::process::exit(1);
    }
    let target = dir.join("cataly-windows-x64/cataly.exe");
    fs::remove_file(&target).unwrap();
    fs::rename(root.join(format!("{version}.exe")), target).unwrap();
}
