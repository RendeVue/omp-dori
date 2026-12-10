//! Install a verified archive without replacing any directory a running OMP may read.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::sha256_hex;
use crate::sys::command::{self, Finished, Output, Spec};
use crate::sys::fs::{check_private_dir, create_atomic, ensure_private_dir, read_private};
use crate::sys::release::Version;

pub(crate) const ARCHIVE_MAX: u64 = crate::worker::FILE_MAX;
pub(crate) const LICENSE_MAX: u64 = 8 * 1024;
// MIT notice added immediately after v0.5.4. A different licence needs a Cataly review.
const MIT: &str = "8060cb81165c0232d36e7d6ccd0078bcee9951e35df98f80c222ec6ea645793d";
const UNPACKED_MAX: u64 = 64 * 1024 * 1024;
const ENTRIES_MAX: usize = 4096;
const POINTER_MAX: u64 = 4096;
const IO_CAP: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Package {
    pub(crate) path: PathBuf,
    pub(crate) id: String,
    pub(crate) archive: PathBuf,
    pub(crate) license: PathBuf,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Revision {
    pub(super) tag: String,
    pub(super) commit: String,
    pub(super) digest: String,
}

pub(super) fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn version(tag: &str) -> Option<Version> {
    let v = Version::parse(tag.strip_prefix('v')?)?;
    (v.stable() && tag == format!("v{v}")).then_some(v)
}

fn verified_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !hex(id, 64) {
        return Err("invalid Superkit archive digest".into());
    }
    Ok(root.join(id))
}

fn installed(root: &Path, id: &str) -> Result<Option<Package>, String> {
    let dir = verified_path(root, id)?;
    match fs::symlink_metadata(&dir) {
        Ok(_) => check_private_dir(&dir).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let path = dir.join("omp-superkit");
    let archive = dir.join("package.zip");
    let license = dir.join("LICENSE");
    if !path.join("index.ts").is_file() || !archive.is_file() || !license.is_file() {
        return Err("managed Superkit cache is incomplete".into());
    }
    Ok(Some(Package {
        path,
        id: id.into(),
        archive,
        license,
    }))
}

pub(super) fn active(root: &Path) -> Result<Option<(Revision, Package)>, String> {
    let Some(bytes) =
        read_private(&root.join("active.json"), POINTER_MAX).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let revision: Revision = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if version(&revision.tag).is_none() || !hex(&revision.commit, 40) {
        return Err("invalid active Superkit release identity".into());
    }
    let package = installed(root, &revision.digest)?.ok_or("active Superkit package is missing")?;
    Ok(Some((revision, package)))
}

struct Stage(PathBuf);

impl Stage {
    fn new(root: &Path) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt as _;

        ensure_private_dir(root).map_err(|e| e.to_string())?;
        let path = root.join(format!(".stage-{}", crate::host::random_hex(16)));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn captured(argv: &[String], cwd: &Path, env: &[(&str, &str)]) -> Result<Finished, String> {
    let result = command::run(&Spec {
        argv,
        cwd: Some(cwd),
        env,
        timeout: Duration::from_secs(15),
        kill_grace: Duration::from_secs(1),
        output_cap: IO_CAP,
        output: Output::Capture,
    })
    .await
    .map_err(|e| e.to_string())?;
    if !result.success() || result.truncated {
        return Err(format!(
            "Superkit preparation command failed ({:?}): {}",
            result.exit,
            String::from_utf8_lossy(&result.stderr)
                .lines()
                .next()
                .unwrap_or_default()
        ));
    }
    Ok(result)
}

/// Only unpack bounded regular files and directories under the official wrapper. Check the ZIP
/// before extraction, including the expanded size, Unix type and lexical path of each member.
fn validate_list(bytes: &[u8]) -> Result<(), String> {
    use std::collections::BTreeSet;

    let text = std::str::from_utf8(bytes).map_err(|_| "invalid ZIP member listing")?;
    let mut lines = text.lines();
    let Some(("Archive:  package.zip", summary)) = lines.next().zip(lines.next()) else {
        return Err("invalid ZIP member listing".into());
    };
    let count: usize = summary
        .rsplit_once("number of entries: ")
        .and_then(|(_, n)| n.parse().ok())
        .filter(|n| (1..=ENTRIES_MAX).contains(n))
        .ok_or("invalid ZIP member count")?;
    let mut size = 0u64;
    let mut names = BTreeSet::new();
    for line in lines.take(count) {
        let mut columns = line.split_ascii_whitespace();
        let kind = columns.next().and_then(|s| s.as_bytes().first()).copied();
        let bytes = columns.nth(2).and_then(|v| v.parse::<u64>().ok());
        let path = columns.nth(5);
        let (Some(kind @ (b'-' | b'd')), Some(bytes), Some(name)) = (kind, bytes, path) else {
            return Err("unsupported Superkit ZIP member".into());
        };
        let canonical = name.strip_suffix('/').unwrap_or(name);
        if columns.next().is_some()
            || (kind == b'd') != name.ends_with('/')
            || (!name.starts_with("omp-superkit/"))
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
            || canonical.split('/').any(|p| matches!(p, "" | "." | ".."))
            || !names.insert(canonical.to_ascii_lowercase())
        {
            return Err(format!("unsafe or duplicate Superkit ZIP member: {name}"));
        }
        size = size.saturating_add(bytes);
        if size > UNPACKED_MAX {
            return Err("expanded Superkit ZIP exceeds 64 MiB".into());
        }
    }
    if names.len() != count || !names.contains("omp-superkit/index.ts") {
        return Err("incomplete Superkit ZIP member listing".into());
    }
    Ok(())
}

fn manifest(path: &Path) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Manifest {
        name: String,
        version: String,
        omp: Entries,
    }
    #[derive(Deserialize)]
    struct Entries {
        extensions: Vec<String>,
    }
    let bytes = fs::read(path.join("package.json")).map_err(|e| e.to_string())?;
    let package: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if package.name != "omp-superkit" || package.omp.extensions != ["./index.ts"] {
        return Err("unexpected Superkit package name or OMP entry point".into());
    }
    let tag = format!("v{}", package.version);
    version(&tag)
        .map(|_| tag)
        .ok_or_else(|| "invalid Superkit package version".into())
}

async fn probe(package: &Path, stage: &Path, omp: &Path, path: Option<&str>) -> Result<(), String> {
    let home = stage.join("probe");
    ensure_private_dir(&home).map_err(|e| e.to_string())?;
    let home = home
        .to_str()
        .ok_or("the Superkit probe home must be UTF-8")?;
    let agent = format!("{home}/agent");
    let mut env = vec![
        ("HOME", home),
        ("PI_CODING_AGENT_DIR", &agent),
        ("XDG_CONFIG_HOME", home),
        ("XDG_STATE_HOME", home),
        ("XDG_CACHE_HOME", home),
        ("XDG_DATA_HOME", home),
        ("OPENAI_API_KEY", "offline-superkit-probe"),
    ];
    env.extend(path.map(|v| ("PATH", v)));
    let argv = [
        omp.display().to_string(),
        "--mode=rpc-ui".into(),
        "--offline".into(),
        "--no-session".into(),
        "--no-extensions".into(),
        "--model=openai/gpt-4o".into(),
        format!("--extension={}", package.display()),
    ];
    let report = captured(&argv, Path::new(home), &env).await?;
    prove_inventory(&report.stdout)
}

fn prove_inventory(stdout: &[u8]) -> Result<(), String> {
    let events: Vec<serde_json::Value> = stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    if let Some(error) = events.iter().find(|v| v["type"] == "extension_error") {
        return Err(format!(
            "stock OMP reported a Superkit extension error: {}",
            error["error"]
        ));
    }
    let advertised = events.iter().any(|value| {
        value["type"] == "available_commands_update"
            && value["commands"].as_array().is_some_and(|commands| {
                [("super", "extension"), ("skill:super", "skill")]
                    .iter()
                    .all(|(name, source)| {
                        commands
                            .iter()
                            .any(|c| c["name"] == *name && c["source"] == *source)
                    })
            })
    });
    if !advertised {
        return Err("stock OMP did not advertise Superkit's command and packaged skill".into());
    }
    Ok(())
}

// Probe receipts are separate from the immutable revision, and identify the OMP executable
// that actually ran. Different hub and worker OMP versions need separate proofs.
fn receipt(root: &Path, id: &str, omp: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt as _;

    let meta = fs::metadata(omp).map_err(|e| format!("OMP executable: {e}"))?;
    let identity = format!(
        "{}:{}:{}:{}:{}",
        omp.display(),
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    Ok(verified_path(root, id)?.join(format!("probe-{}", sha256_hex(identity.as_bytes()))))
}

pub(crate) async fn cached_remote(
    root: &Path,
    id: &str,
    omp: &Path,
    path: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let root = root.join("superkit");
    let Some(package) = installed(&root, id)? else {
        return Ok(None);
    };
    prove_cached(&root, &package, omp, path).await?;
    Ok(Some(package.path))
}

pub(crate) async fn install_remote(
    root: &Path,
    id: &str,
    archive: &[u8],
    license: &[u8],
    omp: &Path,
    path: Option<&str>,
) -> Result<PathBuf, String> {
    Ok(install(
        &root.join("superkit"),
        id,
        archive,
        license,
        (omp, path),
        None,
    )
    .await?
    .path)
}

pub(super) async fn install(
    root: &Path,
    id: &str,
    archive: &[u8],
    license: &[u8],
    (omp, omp_path): (&Path, Option<&str>),
    tag: Option<&str>,
) -> Result<Package, String> {
    let dest = verified_path(root, id)?;
    if archive.len() as u64 > ARCHIVE_MAX || sha256_hex(archive) != id {
        return Err("Superkit archive failed SHA-256 or size verification".into());
    }
    if license.len() as u64 > LICENSE_MAX || sha256_hex(license) != MIT {
        return Err("Superkit release is missing its expected MIT licence".into());
    }
    let marker = receipt(root, id, omp)?;
    if let Some(package) = installed(root, id)? {
        check_tag(&package.path, tag)?;
        prove_cached(root, &package, omp, omp_path).await?;
        return Ok(package);
    }
    let stage = Stage::new(root)?;
    let archive_name = "package.zip".to_string();
    create_atomic(&stage.0.join(&archive_name), archive).map_err(|e| e.to_string())?;
    create_atomic(&stage.0.join("LICENSE"), license).map_err(|e| e.to_string())?;
    let locale = [("LC_ALL", "C")];
    let listing = captured(
        &[
            "unzip".into(),
            "-Z".into(),
            "-l".into(),
            archive_name.clone(),
        ],
        &stage.0,
        &locale,
    )
    .await?;
    validate_list(&listing.stdout)?;
    captured(
        &["unzip".into(), "-q".into(), archive_name],
        &stage.0,
        &locale,
    )
    .await?;
    let path = stage.0.join("omp-superkit");
    check_tag(&path, tag)?;
    let notice = path.join("LICENSE");
    match fs::read(&notice) {
        Ok(bytes) if bytes == license => {}
        Ok(_) => {
            return Err("the packaged Superkit licence disagrees with the pinned commit".into());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_atomic(&notice, license).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(e.to_string()),
    }
    probe(&path, &stage.0, omp, omp_path).await?;
    fs::remove_dir_all(stage.0.join("probe")).map_err(|e| e.to_string())?;
    let marker_name = marker
        .file_name()
        .ok_or("invalid Superkit probe receipt path")?;
    create_atomic(&stage.0.join(marker_name), b"ok").map_err(|e| e.to_string())?;
    match fs::rename(&stage.0, &dest) {
        Ok(()) => {}
        // Another worker connection can prepare this same archive. Its complete directory wins.
        Err(e) => {
            if installed(root, id)?.is_none() {
                return Err(e.to_string());
            }
            crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
        }
    }
    installed(root, id)?.ok_or_else(|| "verified Superkit package was not installed".into())
}

fn check_tag(path: &Path, tag: Option<&str>) -> Result<(), String> {
    let seen = manifest(path)?;
    if tag.is_some_and(|tag| tag != seen) {
        return Err("the Superkit package version disagrees with its release tag".into());
    }
    Ok(())
}

pub(super) async fn prove_cached(
    root: &Path,
    package: &Package,
    omp: &Path,
    path: Option<&str>,
) -> Result<(), String> {
    let marker = receipt(root, &package.id, omp)?;
    if read_private(&marker, 8)
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some(b"ok")
    {
        let stage = Stage::new(root)?;
        probe(&package.path, &stage.0, omp, path).await?;
        crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_advertised_command_does_not_hide_an_initialization_failure() {
        let commands = br#"{"type":"available_commands_update","commands":[{"name":"super","source":"extension"},{"name":"skill:super","source":"skill"}]}"#;
        assert!(prove_inventory(commands).is_ok());
        let mut failing = br#"{"type":"extension_error","error":"module unavailable"}"#.to_vec();
        failing.push(b'\n');
        failing.extend(commands);
        assert!(
            prove_inventory(&failing)
                .unwrap_err()
                .contains("module unavailable")
        );
        assert!(prove_inventory(b"{\"type\":\"ready\"}").is_err());
    }

    #[test]
    fn archive_members_must_be_bounded_regular_files_under_the_package() {
        let listing = |second: &str| {
            format!(
                "Archive:  package.zip\nZip file size: 123 bytes, number of entries: 2\n\
                 -rw-r--r--  3.0 unx 200 t- 100 defN 26-Dec-10 14:45 omp-superkit/index.ts\n{second}\n"
            )
        };
        let row =
            |kind, bytes, name| format!("{kind} 3.0 unx {bytes} t- 10 stor 26-Dec-10 14:45 {name}");
        assert!(
            validate_list(listing(&row("-rw-r--r--", 100, "omp-superkit/package.json")).as_bytes())
                .is_ok()
        );
        for invalid in [
            row("lrwxrwxrwx", 100, "omp-superkit/link"),
            row("-rw-r--r--", 100, "omp-superkit/../outside"),
            row("-rw-r--r--", 100, "omp-superkit/INDEX.TS"),
            row("-rw-r--r--", UNPACKED_MAX, "omp-superkit/too-big"),
        ] {
            assert!(
                validate_list(listing(&invalid).as_bytes()).is_err(),
                "{invalid}"
            );
        }
    }
}
