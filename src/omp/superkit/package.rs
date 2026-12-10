//! Install a verified archive without replacing any directory a running OMP may read.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::sha256_hex;
use crate::sys::command::{self, Finished, Output, Spec};
use crate::sys::fs::{check_private_dir, create_atomic, ensure_private_dir, read_private};
use crate::sys::release::Version;

pub(super) const ARCHIVE_MAX: u64 = 8 * 1024 * 1024;
pub(super) const LICENSE_MAX: u64 = 8 * 1024;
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
    pub(crate) tag: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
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
        tag: manifest(&path)?,
        path,
        id: id.into(),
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
    check_provenance(root, &package, &revision)?;
    Ok(Some((revision, package)))
}

fn provenance(root: &Path, package: &Package) -> Result<Revision, String> {
    let dir = verified_path(root, &package.id)?;
    let record =
        read_private(&dir.join("provenance.json"), POINTER_MAX).map_err(|e| e.to_string())?;
    let revision: Revision = if let Some(record) = record {
        serde_json::from_slice(&record).map_err(|e| e.to_string())?
    } else {
        // Older versions also verified and cached this exact compiled-in archive.
        let seed = super::release::seed_revision();
        if package.tag != seed.tag || package.id != seed.digest {
            return Err("managed Superkit cache has no verified release provenance".into());
        }
        seed
    };
    if revision.tag != package.tag || revision.digest != package.id || !hex(&revision.commit, 40) {
        return Err("managed Superkit cache has different release provenance".into());
    }
    Ok(revision)
}

fn check_provenance(root: &Path, package: &Package, expected: &Revision) -> Result<(), String> {
    if provenance(root, package)? != *expected {
        return Err("managed Superkit cache does not match the pinned release".into());
    }
    Ok(())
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

pub(super) struct SessionProbe {
    pub(super) deadline: Instant,
    pub(super) cancel: watch::Receiver<bool>,
}

async fn captured(
    argv: &[String],
    cwd: &Path,
    env: &[(&str, &str)],
    session: Option<SessionProbe>,
) -> Result<Finished, String> {
    let (timeout, cancel) = match session {
        Some(probe) if *probe.cancel.borrow() => {
            return Err("managed Superkit verification cancelled".into());
        }
        Some(probe) => (
            probe.deadline.saturating_duration_since(Instant::now()),
            Some(probe.cancel),
        ),
        None => (Duration::from_secs(15), None),
    };
    if timeout.is_zero() {
        return Err("managed Superkit verification timed out".into());
    }
    // The command, not an outer timeout, owns its child through termination and pipe drain.
    let child = command::spawn(&Spec {
        argv,
        cwd: Some(cwd),
        env,
        timeout,
        kill_grace: Duration::from_secs(1),
        output_cap: IO_CAP,
        output: Output::Capture,
    })
    .map_err(|e| e.to_string())?;
    let result = child.wait(cancel).await;
    if result.timed_out {
        return Err("managed Superkit verification timed out".into());
    }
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

/// Only create regular files and directories under the official wrapper, with one disk-write budget
/// shared by every member. Declared ZIP sizes are only consistency checks, never the budget.
fn extract_zip(root: &Path, input: impl Read + Seek, limit: u64) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(input).map_err(|e| e.to_string())?;
    if !(1..=ENTRIES_MAX).contains(&archive.len()) {
        return Err("invalid Superkit ZIP member count".into());
    }
    archive
        .validate_header_consistency()
        .map_err(|e| e.to_string())?;
    let mut names = BTreeSet::new();
    let mut remaining = limit;
    for index in 0..archive.len() {
        let mut member = archive.by_index(index).map_err(|e| e.to_string())?;
        let name = member.name().map_err(|e| e.to_string())?;
        let directory = member.is_dir();
        let mode = member.unix_mode().unwrap_or_default();
        let kind = mode & 0o170_000;
        let canonical = member_path(&name)
            .filter(|p| names.insert(p.to_ascii_lowercase()))
            .ok_or_else(|| format!("unsafe or duplicate Superkit ZIP member: {name}"))?;
        let path = root.join(canonical);
        if directory && matches!(kind, 0 | 0o040_000) && member.size() == 0 {
            fs::create_dir_all(path).map_err(|e| e.to_string())?;
            continue;
        }
        if directory || !matches!(kind, 0 | 0o100_000) {
            return Err(format!("unsafe or duplicate Superkit ZIP member: {name}"));
        }
        let parent = path
            .parent()
            .ok_or("missing Superkit ZIP member directory")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600 | (mode & 0o100))
            .open(&path)
            .map_err(|e| e.to_string())?;
        let written =
            io::copy(&mut (&mut member).take(remaining), &mut output).map_err(|e| e.to_string())?;
        remaining -= written;
        // Probe EOF without writing another byte, even when the limit was reached exactly.
        let mut extra = [0; 1];
        if member.read(&mut extra).map_err(|e| e.to_string())? != 0 {
            return Err(format!(
                "expanded Superkit ZIP exceeds its {limit}-byte limit"
            ));
        }
        if written != member.size() {
            return Err("Superkit ZIP member size does not match its contents".into());
        }
    }
    if !root.join("omp-superkit/index.ts").is_file() {
        return Err("Superkit ZIP is missing its entry point".into());
    }
    Ok(())
}

fn member_path(name: &str) -> Option<&str> {
    let canonical = name.strip_suffix('/').unwrap_or(name);
    (name.starts_with("omp-superkit/")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
        && !canonical.split('/').any(|p| matches!(p, "" | "." | "..")))
    .then_some(canonical)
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

async fn probe(
    package: &Path,
    stage: &Path,
    omp: &Path,
    path: Option<&str>,
    session: Option<SessionProbe>,
) -> Result<(), String> {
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
    let report = captured(&argv, Path::new(home), &env, session).await?;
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
fn receipt(root: &Path, id: &str, omp: &Path) -> Result<Option<PathBuf>, String> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let mut file = fs::File::open(omp).map_err(|e| format!("OMP executable: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("OMP executable: {e}"))?;
    if !meta.is_file() {
        return Err("OMP must resolve to a regular executable".into());
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic)
        .map_err(|e| format!("OMP executable: {e}"))?;
    // A script or other launcher can select a different OMP without changing its own file.
    if !matches!(
        &magic,
        b"\x7fELF" | b"\xcf\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf"
    ) {
        return Ok(None);
    }
    let identity = format!(
        "{}:{}:{}:{}:{}",
        omp.display(),
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    Ok(Some(verified_path(root, id)?.join(format!(
        "probe-{}",
        sha256_hex(identity.as_bytes())
    ))))
}

pub(super) async fn cached_remote(
    root: &Path,
    tag: &str,
    id: &str,
    omp: &Path,
    path: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(package) = installed(root, id)? else {
        return Ok(None);
    };
    if provenance(root, &package)?.tag != tag {
        return Err("managed Superkit cache does not match the hub tag".into());
    }
    prove_cached(root, &package, omp, path, None).await?;
    Ok(Some(package.path))
}

pub(super) async fn install(
    root: &Path,
    revision: &Revision,
    archive: &[u8],
    license: &[u8],
    (omp, omp_path): (&Path, Option<&str>),
    verify: impl AsyncFnOnce(&Path) -> Result<(), String>,
) -> Result<Package, String> {
    let id = revision.digest.as_str();
    let dest = verified_path(root, id)?;
    if archive.len() as u64 > ARCHIVE_MAX || sha256_hex(archive) != id {
        return Err("Superkit archive failed SHA-256 or size verification".into());
    }
    if license.len() as u64 > LICENSE_MAX || sha256_hex(license) != MIT {
        return Err("Superkit release is missing its expected MIT licence".into());
    }
    let marker = receipt(root, id, omp)?;
    if let Some(package) = installed(root, id)? {
        check_provenance(root, &package, revision)?;
        prove_cached(root, &package, omp, omp_path, None).await?;
        return Ok(package);
    }
    let stage = Stage::new(root)?;
    let archive_path = stage.0.join("package.zip");
    create_atomic(&archive_path, archive).map_err(|e| e.to_string())?;
    create_atomic(&stage.0.join("LICENSE"), license).map_err(|e| e.to_string())?;
    // Move stage ownership into the blocking task so cancellation cannot leave a partial tree.
    let stage = tokio::task::spawn_blocking(move || {
        let input = File::open(archive_path).map_err(|e| e.to_string())?;
        extract_zip(&stage.0, input, UNPACKED_MAX)?;
        Ok::<_, String>(stage)
    })
    .await
    .map_err(|e| e.to_string())??;
    let path = stage.0.join("omp-superkit");
    if manifest(&path)? != revision.tag {
        return Err("the Superkit package version disagrees with its release tag".into());
    }
    verify(&path).await?;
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
    probe(&path, &stage.0, omp, omp_path, None).await?;
    fs::remove_dir_all(stage.0.join("probe")).map_err(|e| e.to_string())?;
    let proof = serde_json::to_vec(revision).map_err(|e| e.to_string())?;
    create_atomic(&stage.0.join("provenance.json"), &proof).map_err(|e| e.to_string())?;
    if let Some(name) = marker.as_deref().and_then(Path::file_name) {
        create_atomic(&stage.0.join(name), b"ok").map_err(|e| e.to_string())?;
    }
    match fs::rename(&stage.0, &dest) {
        Ok(()) => {}
        // Another worker connection can prepare this same archive. Its complete directory wins.
        Err(e) => {
            let present = installed(root, id)?.ok_or_else(|| e.to_string())?;
            check_provenance(root, &present, revision)?;
            if let Some(marker) = marker {
                crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
            }
        }
    }
    installed(root, id)?.ok_or_else(|| "verified Superkit package was not installed".into())
}

pub(super) async fn prove_cached(
    root: &Path,
    package: &Package,
    omp: &Path,
    path: Option<&str>,
    session: Option<SessionProbe>,
) -> Result<(), String> {
    let marker = receipt(root, &package.id, omp)?;
    if let Some(marker) = &marker
        && read_private(marker, 8)
            .map_err(|e| e.to_string())?
            .as_deref()
            == Some(b"ok")
    {
        return Ok(());
    }
    let stage = Stage::new(root)?;
    probe(&package.path, &stage.0, omp, path, session).await?;
    if let Some(marker) = marker {
        crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write as _};

    #[tokio::test]
    async fn a_non_seed_cache_cannot_activate_without_its_matching_provenance() {
        let root = crate::sys::fs::tests::scratch("superkit-cache-provenance");
        let revision = Revision {
            tag: "v0.5.5".into(),
            commit: "a".repeat(40),
            digest: "6".repeat(64),
        };
        let dir = root.join(&revision.digest);
        let package = dir.join("omp-superkit");
        ensure_private_dir(&dir).unwrap();
        fs::create_dir(&package).unwrap();
        fs::write(package.join("index.ts"), b"").unwrap();
        fs::write(
            package.join("package.json"),
            br#"{"name":"omp-superkit","version":"0.5.5","omp":{"extensions":["./index.ts"]}}"#,
        )
        .unwrap();
        fs::write(dir.join("package.zip"), b"").unwrap();
        fs::write(dir.join("LICENSE"), b"").unwrap();
        let record = serde_json::to_vec(&revision).unwrap();
        create_atomic(&root.join("active.json"), &record).unwrap();
        assert!(
            active(&root)
                .unwrap_err()
                .contains("no verified release provenance")
        );
        let no_omp = root.join("not-installed");
        let error = cached_remote(&root, &revision.tag, &revision.digest, &no_omp, None)
            .await
            .unwrap_err();
        assert!(error.contains("no verified release provenance"));

        create_atomic(&dir.join("provenance.json"), &record).unwrap();
        let error = cached_remote(&root, "v0.5.6", &revision.digest, &no_omp, None)
            .await
            .unwrap_err();
        assert!(error.contains("does not match the hub tag"));
        assert_eq!(active(&root).unwrap().unwrap().1.path, package);
    }

    #[test]
    fn a_launcher_script_cannot_reuse_an_otherwise_successful_probe() {
        let root = crate::sys::fs::tests::scratch("superkit-launcher");
        let script = root.join("omp");
        fs::write(&script, "#!/bin/sh\nexec \"$OMP_RUNTIME\" \"$@\"\n").unwrap();
        assert_eq!(receipt(&root, &"7".repeat(64), &script).unwrap(), None);
    }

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
    fn extraction_caps_bytes_written_across_normal_deflated_members() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("omp-superkit/index.ts", options).unwrap();
        zip.write_all(b"index").unwrap();
        zip.start_file("omp-superkit/package.json", options)
            .unwrap();
        zip.write_all(b"manifest").unwrap();
        let bytes = zip.finish().unwrap().into_inner();

        let normal = crate::sys::fs::tests::scratch("superkit-zip-normal");
        extract_zip(&normal, Cursor::new(bytes.as_slice()), 13).unwrap();
        assert_eq!(
            fs::read(normal.join("omp-superkit/index.ts")).unwrap(),
            b"index"
        );
        assert_eq!(
            fs::read(normal.join("omp-superkit/package.json")).unwrap(),
            b"manifest"
        );

        let limited = crate::sys::fs::tests::scratch("superkit-zip-limited");
        let error = extract_zip(&limited, Cursor::new(bytes), 10).unwrap_err();
        assert!(error.contains("10-byte limit"), "{error}");
        assert_eq!(
            fs::read(limited.join("omp-superkit/package.json")).unwrap(),
            b"manif"
        );
    }
}
