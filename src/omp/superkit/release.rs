//! Follow the official stable release, pin its tag to a commit and its ZIP to a digest.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::relay::http;
use crate::sys::fs::write_atomic;

use super::package::{self, ARCHIVE_MAX, LICENSE_MAX, Revision};

const GITHUB: &str = "https://github.com/dbc-hbin/omp-superkit";
const API: &str = "https://api.github.com/repos/dbc-hbin/omp-superkit";
const RAW: &str = "https://raw.githubusercontent.com/dbc-hbin/omp-superkit";
const SEED_TAG: &str = "v0.5.4";
const SEED_COMMIT: &str = "c02ee5fdb324fd66aa8265f102cd9f8eb655341c";
const SEED_DIGEST: &str = "1e2b1e9e28b11579635f535c607bbebb30bd456e51981604aa0a0f68a71b7b3d";
// The MIT grant was added immediately after the seed tag; no runtime source changed.
const LICENSE_COMMIT: &str = "24b58d4ed1b97102287efde584636d4c5c210220";
const METADATA_MAX: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

impl Release {
    fn package(&self) -> Result<(&str, &str), String> {
        if self.draft || self.prerelease || package::version(&self.tag_name).is_none() {
            return Err("GitHub did not return a stable Superkit release tag".into());
        }
        let version = self.tag_name.trim_start_matches('v');
        let name = format!("omp-superkit-{version}.zip");
        let url = format!("{GITHUB}/releases/download/{}/{name}", self.tag_name);
        let mut matches = self.assets.iter().filter(|asset| asset.name == name);
        let asset = matches
            .next()
            .ok_or("Superkit release has no official ZIP")?;
        if matches.next().is_some() || asset.browser_download_url != url {
            return Err("Superkit release ZIP is not unique or not at its official URL".into());
        }
        let id = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|d| package::hex(d, 64))
            .ok_or("Superkit release ZIP has no valid SHA-256 digest")?;
        Ok((&asset.browser_download_url, id))
    }
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct Comparison {
    status: String,
}

async fn get(url: &str, limit: u64, hosts: &[&str]) -> Result<Vec<u8>, String> {
    tokio::time::timeout(
        Duration::from_secs(20),
        http::download_from(url, usize::try_from(limit).unwrap_or(usize::MAX), |base| {
            base.is_tls() && hosts.contains(&base.host()) && base.authority() == base.host()
        }),
    )
    .await
    .map_err(|_| "Superkit download exceeded 20 s".to_string())?
}

async fn json<T: serde::de::DeserializeOwned>(suffix: &str) -> Result<T, String> {
    let body = get(
        &format!("{API}/{suffix}"),
        METADATA_MAX,
        &["api.github.com"],
    )
    .await?;
    serde_json::from_slice(&body).map_err(|e| format!("Superkit release metadata: {e}"))
}

async fn license(commit: &str) -> Result<Vec<u8>, String> {
    get(
        &format!("{RAW}/{commit}/LICENSE"),
        LICENSE_MAX,
        &["raw.githubusercontent.com"],
    )
    .await
}

async fn stage(
    root: &Path,
    omp: &Path,
    revision: &Revision,
    url: &str,
    license_commit: &str,
) -> Result<(), String> {
    let (archive, license) = tokio::try_join!(
        get(
            url,
            ARCHIVE_MAX,
            &["github.com", "release-assets.githubusercontent.com"]
        ),
        license(license_commit),
    )?;
    package::install(
        root,
        &revision.digest,
        &archive,
        &license,
        (omp, None),
        Some(&revision.tag),
    )
    .await?;
    let record = serde_json::to_vec(revision).map_err(|e| e.to_string())?;
    write_atomic(&root.join("active.json"), &record).map_err(|e| e.to_string())
}

async fn seed(root: &Path, omp: &Path) -> Result<String, String> {
    let revision = Revision {
        tag: SEED_TAG.into(),
        commit: SEED_COMMIT.into(),
        digest: SEED_DIGEST.into(),
    };
    let url = format!("{GITHUB}/releases/download/{SEED_TAG}/omp-superkit-0.5.4.zip");
    stage(root, omp, &revision, &url, LICENSE_COMMIT).await?;
    Ok(revision.tag)
}

pub(super) async fn update(root: &Path, omp: &Path) -> Result<Option<String>, String> {
    let current = package::active(root)?;
    let latest = update_latest(root, omp, current.as_ref().map(|(r, _)| r)).await;
    if current.is_none() && matches!(latest, Err(_) | Ok(None)) {
        match seed(root, omp).await {
            Ok(tag) => return Ok(Some(tag)),
            Err(seed) => {
                return Err(match latest {
                    Err(latest) => format!("{latest}; pinned Superkit fallback: {seed}"),
                    Ok(_) => seed,
                });
            }
        }
    }
    latest
}

async fn update_latest(
    root: &Path,
    omp: &Path,
    current: Option<&Revision>,
) -> Result<Option<String>, String> {
    let latest: Release = json("releases/latest").await?;
    let (url, digest) = latest.package()?;
    let tag = latest.tag_name.as_str();
    match package::version(tag).cmp(&package::version(current.map_or(SEED_TAG, |r| &r.tag))) {
        std::cmp::Ordering::Less => return Ok(None),
        std::cmp::Ordering::Equal => {
            if digest != current.map_or(SEED_DIGEST, |r| r.digest.as_str()) {
                return Err("an already pinned Superkit release tag changed its ZIP".into());
            }
            return Ok(None);
        }
        std::cmp::Ordering::Greater => {}
    }
    let head: Commit = json(&format!("commits/{tag}")).await?;
    if !package::hex(&head.sha, 40) {
        return Err("GitHub did not resolve Superkit's tag to a commit".into());
    }
    let base = current.map_or(SEED_COMMIT, |r| r.commit.as_str());
    let comparison: Comparison =
        json(&format!("compare/{base}...{}?per_page=1&page=2", head.sha)).await?;
    if comparison.status != "ahead" {
        return Err("the latest Superkit tag is not a fast-forward of the pinned commit".into());
    }
    let revision = Revision {
        tag: tag.into(),
        commit: head.sha,
        digest: digest.into(),
    };
    stage(root, omp, &revision, url, &revision.commit).await?;
    Ok(Some(revision.tag))
}
