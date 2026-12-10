//! Follow the official stable release, pin its tag to a commit and its ZIP to a digest.

mod source;

use std::path::{Path, PathBuf};
use std::time::Duration;

use hyper::Method;
use hyper::header::{CACHE_CONTROL, HeaderValue};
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

/// Download on the worker rather than putting archive bytes in front of live RPC traffic.
pub(crate) async fn prepare_worker(
    root: &Path,
    tag: &str,
    digest: &str,
    omp: &Path,
    path: Option<&str>,
) -> Result<PathBuf, String> {
    if package::version(tag) < package::version(SEED_TAG) || !package::hex(digest, 64) {
        return Err("invalid worker Superkit release pin".into());
    }
    if tag == SEED_TAG && digest != SEED_DIGEST {
        return Err("worker Superkit seed does not match the pinned SHA-256".into());
    }
    let root = root.join("superkit");
    if let Some(cached) = package::cached_remote(&root, tag, digest, omp, path).await? {
        return Ok(cached);
    }
    if tag == SEED_TAG {
        return Ok(install_seed(&root, (omp, path)).await?.path);
    }
    let release: Release = json(&format!("releases/tags/{tag}")).await?;
    let (_, remote_digest) = release.package()?;
    if release.tag_name != tag || remote_digest != digest {
        return Err("GitHub's worker Superkit release does not match the hub pin".into());
    }
    let published = Published::resolve(&release).await?;
    require_ahead(SEED_COMMIT, &published.revision.commit).await?;
    Ok(published.install(&root, (omp, path)).await?.path)
}

fn package_url(tag: &str) -> String {
    let version = tag.trim_start_matches('v');
    format!("{GITHUB}/releases/download/{tag}/omp-superkit-{version}.zip")
}

#[derive(Deserialize)]
struct Release {
    id: u64,
    tag_name: String,
    target_commitish: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    immutable: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

impl Release {
    fn package(&self) -> Result<(&Asset, &str), String> {
        if self.draft || self.prerelease || package::version(&self.tag_name).is_none() {
            return Err("GitHub did not return a stable Superkit release tag".into());
        }
        let version = self.tag_name.trim_start_matches('v');
        let name = format!("omp-superkit-{version}.zip");
        let url = package_url(&self.tag_name);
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
        Ok((asset, id))
    }

    fn check_target(&self, commit: &Commit) -> Result<(), String> {
        // The manual publisher supplies an exact --target SHA. A branch name cannot
        // independently bind a mutable release to the commit named by its Git tag.
        if !self.immutable && self.target_commitish != commit.sha {
            return Err("the Superkit release target does not match its pinned tag commit".into());
        }
        Ok(())
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct Commit {
    sha: String,
    commit: CommitDetails,
}

#[derive(Deserialize, PartialEq, Eq)]
struct CommitDetails {
    tree: TreeId,
}

#[derive(Deserialize, PartialEq, Eq)]
struct TreeId {
    sha: String,
}

async fn resolve_tag(tag: &str) -> Result<Commit, String> {
    let head: Commit = json(&format!("commits/refs%2Ftags%2F{tag}")).await?;
    if !package::hex(&head.sha, 40) || !package::hex(&head.commit.tree.sha, 40) {
        return Err("GitHub did not resolve Superkit's tag to a commit and source tree".into());
    }
    Ok(head)
}

struct Published<'a> {
    release: &'a Release,
    asset: &'a Asset,
    head: Commit,
    revision: Revision,
}

impl<'a> Published<'a> {
    async fn resolve(release: &'a Release) -> Result<Self, String> {
        let (asset, digest) = release.package()?;
        let tag = &release.tag_name;
        let head = resolve_tag(tag).await?;
        release.check_target(&head)?;
        let revision = Revision {
            tag: tag.clone(),
            commit: head.sha.clone(),
            digest: digest.into(),
        };
        Ok(Self {
            release,
            asset,
            head,
            revision,
        })
    }

    async fn verify_source(&self, path: &Path) -> Result<(), String> {
        if !self.release.immutable {
            source::verify(path, &self.head.commit.tree.sha).await?;
        }
        self.recheck().await
    }

    async fn recheck(&self) -> Result<(), String> {
        if self.release.immutable {
            // GitHub already locks both the tag and the asset on immutable publication.
            return Ok(());
        }
        let tag = &self.revision.tag;
        let route = format!("releases/tags/{tag}");
        let (release, head) = tokio::try_join!(json::<Release>(&route), resolve_tag(tag))?;
        self.check_unchanged(&release, &head)
    }

    fn check_unchanged(&self, release: &Release, head: &Commit) -> Result<(), String> {
        let (asset, digest) = release.package()?;
        release.check_target(head)?;
        if release.id != self.release.id
            || release.immutable != self.release.immutable
            || release.tag_name != self.revision.tag
            || asset.id != self.asset.id
            || digest != self.revision.digest
            || head != &self.head
        {
            return Err("the Superkit release or tag changed during verification".into());
        }
        Ok(())
    }

    async fn install(
        &self,
        root: &Path,
        omp: (&Path, Option<&str>),
    ) -> Result<package::Package, String> {
        let license_commit = if self.revision.tag == SEED_TAG {
            LICENSE_COMMIT
        } else {
            &self.revision.commit
        };
        let (archive, license) =
            download_bundle(&self.asset.browser_download_url, license_commit).await?;
        package::install(
            root,
            &self.revision,
            &archive,
            &license,
            omp,
            async |path| self.verify_source(path).await,
        )
        .await
    }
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
    let base = http::Base::parse(API)?;
    let path = format!("/{suffix}");
    let request = http::Request {
        method: Method::GET,
        path: &path,
        // Release/tag snapshots must be revalidated instead of accepting a fresh cached reply.
        headers: vec![(CACHE_CONTROL, HeaderValue::from_static("no-cache"))],
        json: None,
        kind: http::Kind::Read,
    };
    let response = http::call(
        &base,
        &request,
        http::Policy {
            attempt: Duration::from_secs(20),
            attempts: 1,
            budget: Duration::ZERO,
        },
        |_| {},
    )
    .await;
    match response {
        http::Outcome::Done(response) => serde_json::from_slice(&response.body)
            .map_err(|e| format!("Superkit release metadata: {e}")),
        http::Outcome::Rejected(response) => Err(format!("HTTP {}", response.status)),
        http::Outcome::Failed(error) | http::Outcome::Uncertain(error) => Err(error),
        http::Outcome::RateLimited(_) => Err("GitHub rate-limited Superkit metadata".into()),
    }
}

async fn license(commit: &str) -> Result<Vec<u8>, String> {
    get(
        &format!("{RAW}/{commit}/LICENSE"),
        LICENSE_MAX,
        &["raw.githubusercontent.com"],
    )
    .await
}

async fn download_bundle(url: &str, license_commit: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    tokio::try_join!(
        get(
            url,
            ARCHIVE_MAX,
            &["github.com", "release-assets.githubusercontent.com"]
        ),
        license(license_commit),
    )
}

pub(super) fn seed_revision() -> Revision {
    Revision {
        tag: SEED_TAG.into(),
        commit: SEED_COMMIT.into(),
        digest: SEED_DIGEST.into(),
    }
}

async fn install_seed(root: &Path, omp: (&Path, Option<&str>)) -> Result<package::Package, String> {
    let url = package_url(SEED_TAG);
    let (archive, license) = download_bundle(&url, LICENSE_COMMIT).await?;
    // This exact ZIP is named by the compiled-in pin, independent of current release metadata.
    package::install(
        root,
        &seed_revision(),
        &archive,
        &license,
        omp,
        async |_| Ok(()),
    )
    .await
}

fn activate(root: &Path, revision: &Revision) -> Result<(), String> {
    let record = serde_json::to_vec(revision).map_err(|e| e.to_string())?;
    write_atomic(&root.join("active.json"), &record).map_err(|e| e.to_string())
}

async fn seed(root: &Path, omp: &Path) -> Result<String, String> {
    install_seed(root, (omp, None)).await?;
    let revision = seed_revision();
    activate(root, &revision)?;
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
    update_from_release(root, omp, current, &latest).await
}

async fn update_from_release(
    root: &Path,
    omp: &Path,
    current: Option<&Revision>,
    latest: &Release,
) -> Result<Option<String>, String> {
    let (_, digest) = latest.package()?;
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
    let published = Published::resolve(latest).await?;
    let base = current.map_or(SEED_COMMIT, |r| r.commit.as_str());
    require_ahead(base, &published.revision.commit).await?;
    published.install(root, (omp, None)).await?;
    // A prior attempt may already have staged this revision without activating it. The source
    // proof can be reused, but current release metadata must still match before activation.
    published.recheck().await?;
    activate(root, &published.revision)?;
    Ok(Some(published.revision.tag))
}

async fn require_ahead(base: &str, head: &str) -> Result<(), String> {
    let comparison: Comparison =
        json(&format!("compare/{base}...{head}?per_page=1&page=2")).await?;
    if comparison.status != "ahead" {
        return Err("the latest Superkit tag is not a fast-forward of the pinned commit".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        let tag = "v0.5.5";
        let url = format!("{GITHUB}/releases/download/{tag}/omp-superkit-0.5.5.zip");
        Release {
            id: 41,
            tag_name: tag.into(),
            target_commitish: "a".repeat(40),
            draft: false,
            prerelease: false,
            immutable: false,
            assets: vec![Asset {
                id: 42,
                name: "omp-superkit-0.5.5.zip".into(),
                browser_download_url: url,
                digest: Some(format!("sha256:{SEED_DIGEST}")),
            }],
        }
    }

    fn commit() -> Commit {
        Commit {
            sha: "a".repeat(40),
            commit: CommitDetails {
                tree: TreeId {
                    sha: "b".repeat(40),
                },
            },
        }
    }

    #[test]
    fn a_release_must_supply_one_official_zip_and_digest() {
        let mut release = release();
        let (asset, digest) = release.package().unwrap();
        assert_eq!(asset.browser_download_url, package_url("v0.5.5"));
        assert_eq!(digest, SEED_DIGEST);
        release.prerelease = true;
        assert!(release.package().is_err());
        release.prerelease = false;
        let asset = release.assets.first_mut().unwrap();
        asset.browser_download_url.push_str("?override=1");
        assert!(release.package().is_err());
        let asset = release.assets.first_mut().unwrap();
        asset.browser_download_url = package_url("v0.5.5");
        asset.digest = None;
        assert!(release.package().is_err());
    }

    #[test]
    fn a_mutable_release_must_name_its_exact_commit_and_keep_its_pin() {
        let initial = release();
        let (asset, digest) = initial.package().unwrap();
        let published = Published {
            release: &initial,
            asset,
            head: commit(),
            revision: Revision {
                tag: initial.tag_name.clone(),
                commit: initial.target_commitish.clone(),
                digest: digest.into(),
            },
        };
        let mut live = release();
        let mut head = commit();
        assert!(published.check_unchanged(&live, &head).is_ok());
        live.target_commitish = "main".into();
        assert!(
            published
                .check_unchanged(&live, &head)
                .unwrap_err()
                .contains("target")
        );
        live.target_commitish = "c".repeat(40);
        head.sha.clone_from(&live.target_commitish);
        assert!(
            published
                .check_unchanged(&live, &head)
                .unwrap_err()
                .contains("changed")
        );
        head = commit();
        live = release();
        live.assets.first_mut().unwrap().digest = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(
            published
                .check_unchanged(&live, &head)
                .unwrap_err()
                .contains("changed")
        );
    }

    #[tokio::test]
    #[ignore = "downloads the live public release and uses an installed stock OMP"]
    async fn published_v054_passes_mutable_verification_and_installs() {
        let root = crate::sys::fs::tests::scratch("published-superkit");
        let omp = std::env::var_os("CATALY_SUPERKIT_TEST_OMP")
            .map(PathBuf::from)
            .or_else(|| crate::omp::resolve("omp"))
            .expect("set CATALY_SUPERKIT_TEST_OMP to a stock OMP binary");
        let release: Release = json("releases/tags/v0.5.4").await.unwrap();
        assert!(!release.immutable);
        // Exercise the ordinary upgrade path, not the compiled-in seed exception.
        let previous: Release = json("releases/tags/v0.5.3").await.unwrap();
        let previous = Published::resolve(&previous).await.unwrap();
        let updated = update_from_release(&root, &omp, Some(&previous.revision), &release)
            .await
            .unwrap();
        assert_eq!(updated.as_deref(), Some(SEED_TAG));
        let (active, installed) = package::active(&root).unwrap().unwrap();
        assert_eq!(active, seed_revision());
        assert_eq!(installed.tag, SEED_TAG);
        assert!(
            installed
                .path
                .join("skills/frontend/references/ui-ux-db/scripts/search.py")
                .is_file()
        );

        // A staged copy can survive an interrupted update that did not write the active pointer.
        std::fs::remove_file(root.join("active.json")).unwrap();
        let updated = update_from_release(&root, &omp, Some(&previous.revision), &release)
            .await
            .unwrap();
        assert_eq!(updated.as_deref(), Some(SEED_TAG));
        assert_eq!(
            package::active(&root).unwrap().unwrap().1.path,
            installed.path
        );
    }
}
