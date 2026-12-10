//! Verify the runtime of a mutable distribution against the official commit's Git tree.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use futures_util::future::try_join_all;
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use serde::Deserialize;

use super::{get, json, package};

const UI_UX_GITLINK: &str = "upstream/skills/ui-ux-pro-max";
const UI_UX_PUBLIC: &str = "https://raw.githubusercontent.com/nextlevelbuilder/ui-ux-pro-max-skill";
const FRONTEND_REFS: &str = "skills/frontend/references/";
const GENERATED_SCRIPT_MAX: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Tree {
    sha: String,
    truncated: bool,
    #[serde(rename = "tree")]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    mode: String,
    sha: String,
}

pub(super) async fn verify(root: &Path, tree: &str) -> Result<(), String> {
    let source: Tree = json(&format!("git/trees/{tree}?recursive=1")).await?;
    let (ui_ux, scripts) = verify_tree(root, tree, &source)?;
    if scripts.is_empty() {
        return Ok(());
    }
    let pin = ui_ux.ok_or("Superkit generated scripts lack their pinned source")?;
    try_join_all(scripts.iter().map(|script| async move {
        let name = script.rsplit('/').next().ok_or("missing script name")?;
        let blob = get(
            &format!("{UI_UX_PUBLIC}/{pin}/src/ui-ux-pro-max/scripts/{name}"),
            GENERATED_SCRIPT_MAX,
            &["raw.githubusercontent.com"],
        )
        .await?;
        verify_script(root, script, &blob)
    }))
    .await?;
    Ok(())
}

fn verify_script(root: &Path, name: &str, blob: &[u8]) -> Result<(), String> {
    let source = std::str::from_utf8(blob).map_err(|e| e.to_string())?;
    let sibling_import = regex::Regex::new(
        r"(?m)^(?:from|import) (?:core|design_system|preview|reasoning_contract|search)\b",
    )
    .map_err(|e| e.to_string())?;
    // Reproduce only the publisher's bytecode-suppression insertion, never run its code.
    let generated =
        sibling_import.replace(source, "import sys\nsys.dont_write_bytecode = True\n$0");
    let bytes = fs::read(root.join(name)).map_err(|e| e.to_string())?;
    if bytes != generated.as_bytes() {
        return Err(format!(
            "Superkit generated script differs from its pinned source: {name}"
        ));
    }
    Ok(())
}

fn runtime_member(path: &str) -> bool {
    // The release recipe names the two shipped READMEs explicitly, unlike npm's glob.
    matches!(
        path,
        "package.json" | "index.ts" | "LICENSE" | "README.md" | "README.ko.md"
    ) || ["src/", "agents/", "prompts/", "skills/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn verify_tree<'a>(
    root: &Path,
    expected_tree: &str,
    source: &'a Tree,
) -> Result<(Option<&'a str>, Vec<String>), String> {
    if source.truncated || source.sha != expected_tree {
        return Err("GitHub did not return the complete pinned Superkit source tree".into());
    }
    let mut tracked = BTreeMap::new();
    let mut ui_ux = None;
    for entry in &source.entries {
        if entry.path == UI_UX_GITLINK && entry.mode == "160000" && package::hex(&entry.sha, 40) {
            ui_ux = Some(entry.sha.as_str());
        }
        if !runtime_member(&entry.path) || entry.mode == "040000" {
            continue;
        }
        if !matches!(entry.mode.as_str(), "100644" | "100755")
            || !package::hex(&entry.sha, 40)
            || tracked
                .insert(entry.path.as_str(), entry.sha.as_str())
                .is_some()
        {
            return Err("unsupported member in the pinned Superkit source tree".into());
        }
    }
    if !tracked.contains_key("package.json") || !tracked.contains_key("index.ts") {
        return Err("the pinned Superkit source tree is missing its runtime entry".into());
    }
    let mut scripts = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for file in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let file = file.map_err(|e| e.to_string())?;
            let path = file.path();
            let kind = file.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or("invalid Superkit runtime member path")?;
            if !kind.is_file() {
                return Err(format!(
                    "Superkit runtime member is not a regular file: {name}"
                ));
            }
            if let Some(expected) = tracked.remove(name) {
                let bytes = fs::read(&path).map_err(|e| e.to_string())?;
                if blob_id(&bytes) != expected {
                    return Err(format!(
                        "Superkit runtime member differs from its pinned commit: {name}"
                    ));
                }
            } else if generated_script(name) {
                scripts.push(name.to_owned());
            } else if !generated_data(name)
                || file
                    .metadata()
                    .map_err(|e| e.to_string())?
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
            {
                return Err(format!(
                    "Superkit runtime member has no pinned source: {name}"
                ));
            }
        }
    }
    if let Some((missing, _)) = tracked.first_key_value() {
        return Err(format!(
            "Superkit ZIP is missing a tracked runtime member: {missing}"
        ));
    }
    Ok((ui_ux, scripts))
}

fn blob_id(bytes: &[u8]) -> String {
    let mut hash = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(format!("blob {}\0", bytes.len()).as_bytes());
    hash.update(bytes);
    let mut id = String::with_capacity(40);
    for byte in hash.finish().as_ref() {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

fn generated_script(name: &str) -> bool {
    matches!(
        name.strip_prefix("skills/frontend/references/ui-ux-db/scripts/"),
        Some("core.py" | "design_system.py" | "preview.py" | "reasoning_contract.py" | "search.py")
    )
}

// These generated references are not tracked upstream. Their integrity rests on the official
// release asset digest; only the publisher's documented data/reference layout is admitted here.
fn generated_data(name: &str) -> bool {
    let Some(relative) = name.strip_prefix(FRONTEND_REFS) else {
        return false;
    };
    let parts = relative.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        ["design", doc]
        | ["designpowers", "vendor", "agents", doc]
        | ["ui-ux-db", "references", doc] => {
            Path::new(doc).extension().is_some_and(|ext| ext == "md")
        }
        ["designpowers", "vendor", "skills", _, "reference.md"]
        | ["designpowers", "vendor", "LICENSE"] => true,
        ["ui-ux-db", "data", csv] | ["ui-ux-db", "data", "stacks", csv] => {
            Path::new(csv).extension().is_some_and(|ext| ext == "csv")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_runtime_changes_and_unexpected_code_are_rejected() {
        let root = crate::sys::fs::tests::scratch("superkit-source");
        let manifest = br#"{"name":"omp-superkit"}"#;
        fs::write(root.join("package.json"), manifest).unwrap();
        fs::write(root.join("index.ts"), b"export default 42;").unwrap();
        let tree = Tree {
            sha: "a".repeat(40),
            truncated: false,
            entries: vec![
                Entry {
                    path: "package.json".into(),
                    mode: "100644".into(),
                    sha: blob_id(manifest),
                },
                Entry {
                    path: "index.ts".into(),
                    mode: "100644".into(),
                    sha: "a4012bff06c1b01c6a1d2ae36b5755568df7cc62".into(),
                },
            ],
        };
        let docs = root.join("skills/frontend/references/design");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("sample.md"), "# Sample design\n").unwrap();
        assert!(verify_tree(&root, &tree.sha, &tree).is_ok());

        fs::write(root.join("index.ts"), b"export default 99;").unwrap();
        assert!(
            verify_tree(&root, &tree.sha, &tree)
                .unwrap_err()
                .contains("differs")
        );
        fs::write(root.join("index.ts"), b"export default 42;").unwrap();
        fs::write(docs.join("sample.py"), "print('sample')\n").unwrap();
        assert!(
            verify_tree(&root, &tree.sha, &tree)
                .unwrap_err()
                .contains("no pinned source")
        );
    }

    #[test]
    fn generated_python_must_match_the_pinned_blob_and_only_the_published_transform() {
        let root = crate::sys::fs::tests::scratch("superkit-source-python");
        let name = "search.py";
        let source = b"from core import search\n";
        fs::write(
            root.join(name),
            b"import sys\nsys.dont_write_bytecode = True\nfrom core import search\n",
        )
        .unwrap();
        assert!(verify_script(&root, name, source).is_ok());
        fs::write(
            root.join(name),
            b"import sys\nsys.dont_write_bytecode = True\nfrom core import search\nprint('changed')\n",
        )
        .unwrap();
        assert!(
            verify_script(&root, name, source)
                .unwrap_err()
                .contains("differs")
        );
    }
}
