//! Launch only a native CLI from a known user installation, never a PATH or npm shim.

use std::fs::File;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};

use super::{Command, OsString, Path, PathBuf, PrivateCwd, app_server};
use crate::sys::fs;

fn executable(path: &Path) -> Option<(PathBuf, Vec<File>)> {
    const FILE_SHARE_READ: u32 = 1;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    // Hold the real parent directories and the checked image against replacement through spawn.
    let (path, mut pins) = fs::windows_transcript_path(path).ok()?;
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    fs::check_transcript_handle(&file).ok()?;
    pins.push(file);
    Some((path, pins))
}

pub(super) fn broker_command(
    mut env_value: impl FnMut(&str) -> Option<OsString>,
) -> Result<(Command, PrivateCwd, Vec<File>), &'static str> {
    let mut absolute = |key| {
        env_value(key)
            .map(|value| {
                let path = Path::new(&value);
                if !path.is_absolute() {
                    return Err("Codex managed-login paths must be absolute");
                }
                fs::windows_local_path(path).map_err(|_| "Invalid local Codex managed-login path")
            })
            .transpose()
    };
    let profile = absolute("USERPROFILE")?.ok_or("Codex voice requires USERPROFILE")?;
    let local = absolute("LOCALAPPDATA")?.ok_or("Codex voice requires LOCALAPPDATA")?;
    let roaming = absolute("APPDATA")?;
    let system = absolute("SystemRoot")?.ok_or("Codex voice requires SystemRoot")?;
    let codex_home = absolute("CODEX_HOME")?;

    let mut candidates = vec![
        profile.join(r".local\bin\codex.exe"),
        profile.join(r".codex\bin\codex.exe"),
        local.join(r"Codex\bin\codex.exe"),
        local.join(r"Programs\Codex\bin\codex.exe"),
        local.join(r"Programs\Codex\codex.exe"),
    ];
    if let Some(roaming) = &roaming {
        let scope = roaming.join(r"npm\node_modules\@openai");
        let native = r"codex-win32-x64\vendor\x86_64-pc-windows-msvc\codex\codex.exe";
        candidates.push(scope.join(r"codex\node_modules\@openai").join(native));
        candidates.push(scope.join(native));
    }
    let (codex, pins) = candidates
        .iter()
        .find_map(|path| executable(path))
        .ok_or("No trusted native Codex CLI installation found")?;
    let cwd = PrivateCwd::create(&local)?;
    let mut command = app_server(&codex);
    command
        .env("USERPROFILE", &profile)
        .env("HOME", profile)
        .env("LOCALAPPDATA", local)
        .env("SystemRoot", system)
        .env("TEMP", &cwd.0)
        .env("TMP", &cwd.0);
    if let Some(roaming) = roaming {
        command.env("APPDATA", roaming);
    }
    if let Some(home) = codex_home {
        command.env("CODEX_HOME", home);
    }
    Ok((command, cwd, pins))
}
