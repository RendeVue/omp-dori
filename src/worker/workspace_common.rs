//! The same reservation, receipt layout and exact cwd contract on every worker.

use std::path::Path;

use serde::Deserialize;

use super::{Directory, WorkspaceIdentity, resolve_workspace};

pub(super) const LANES: &str = "lanes";
pub(super) const STAGING: &str = ".workspace-staging";
pub(super) const WORK: &str = "work";
pub(super) const RECEIPT: &str = ".workspace";
pub(super) const TOKEN_LEN: usize = 32;

#[derive(Deserialize)]
pub(in crate::worker) struct Params {
    #[serde(flatten)]
    pub(in crate::worker) identity: WorkspaceIdentity,
    pub(in crate::worker) create: bool,
    pub(in crate::worker) root_id: Option<String>,
}

pub(super) fn random_token() -> Result<String, ring::error::Unspecified> {
    use ring::rand::SecureRandom as _;

    let mut bytes = [0; TOKEN_LEN / 2];
    ring::rand::SystemRandom::new().fill(&mut bytes)?;
    Ok(crate::sys::hex(&bytes))
}

pub(super) fn valid_token(token: &[u8]) -> bool {
    token.len() == TOKEN_LEN
        && token
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// Allocates or verifies the working directory for the hub's lane key and token.
pub(in crate::worker) fn resolve(
    root: &Path,
    workspace: &WorkspaceIdentity,
    root_id: Option<&str>,
) -> Result<Directory, String> {
    if let Some(error) = crate::lanes::record::key_error(&workspace.key) {
        return Err(error);
    }
    if !valid_token(workspace.token.as_bytes()) {
        return Err("workspace token must be 32 lowercase hex digits".into());
    }
    resolve_workspace(root, workspace, root_id)
        .map_err(|e| format!("workspace for '{}': {e}", workspace.key))
}

/// Opens the allocation and requires its exact canonical path saved by the hub.
pub(in crate::worker) fn open_verified(
    root: &Path,
    identity: &WorkspaceIdentity,
    cwd: &Path,
) -> Result<Directory, String> {
    let directory = resolve(root, identity, None)?;
    if directory.cwd.as_os_str() != cwd.as_os_str() {
        return Err("cwd does not match the verified worker workspace".into());
    }
    Ok(directory)
}
