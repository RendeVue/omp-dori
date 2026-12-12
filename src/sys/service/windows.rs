//! Current-user sign-in startup. A hidden instance of the verified release waits on one hub
//! process, never a process name or bare PID. A new start invalidates any pending retry.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use winsafe::guard::CloseHandleGuard;
use winsafe::{HKEY, HPROCESS, RegistryValue, co};

use super::{ENV_FILE_MAX, Unit, plain_value, recovery_delay};
use crate::sys::command::PASS_ENV;
use crate::sys::fs::{read_private, write_atomic};
use crate::sys::install::{self, Layout};
use crate::sys::lock::{self, HubLock, LockOutcome};
use crate::sys::paths::Paths;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "Cataly";
pub(crate) const STARTUP_ARG: &str = "--cataly-windows-startup";
pub(crate) const SUPERVISE_ARG: &str = "--cataly-windows-supervise";
pub(crate) const ADOPT_ARG: &str = "--cataly-windows-adopt";
const ACTIVATION: &str = "CATALY_SERVICE_ACTIVATION";
const ADOPT: &str = "CATALY_SERVICE_ADOPT";
const STARTUP_MAX: u64 = 64 * 1024;
const PATH_ENV: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "CATALY_SOCKET",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
    "BUN_INSTALL",
    "NPM_CONFIG_PREFIX",
];

#[derive(Deserialize, Serialize)]
struct Startup {
    command: String,
    path: String,
    env_file: PathBuf,
    credentials: Vec<String>,
    dirs: Vec<(String, String)>,
    // An older facade launches the hub directly. The hub adopts its existing registration.
    #[serde(default)]
    activation: String,
}

pub(super) fn path_line<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> String {
    let mut seen = HashSet::new();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let paths = dirs
        .into_iter()
        .map(Path::to_path_buf)
        .chain(std::env::split_paths(&inherited))
        .filter(|p| p.is_absolute() && !p.as_os_str().to_string_lossy().contains('"'))
        .filter(|p| seen.insert(p.as_os_str().to_ascii_lowercase()));
    std::env::join_paths(paths).map_or_else(|_| String::new(), |v| v.to_string_lossy().into_owned())
}

fn registration(layout: &Layout) -> Result<String, String> {
    let installed = layout.installed_command();
    let path = std::fs::canonicalize(&installed).map_err(|e| e.to_string())?;
    let exe = path.to_str().ok_or("the command path is not Unicode")?;
    if !installed.is_absolute() || exe.contains('"') {
        return Err("the command path cannot be a Windows sign-in entry".into());
    }
    let command = format!("\"{exe}\" {STARTUP_ARG}");
    if command.encode_utf16().count() > 259 {
        return Err("the command exceeds the Windows sign-in entry limit".into());
    }
    Ok(command)
}

fn read(layout: &Layout) -> Result<Option<Startup>, String> {
    let path = layout.service_marker();
    read_private(&path, STARTUP_MAX)
        .map_err(|e| e.to_string())?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())))
        .transpose()
}

fn key_error(e: co::ERROR) -> String {
    format!("HKCU\\{RUN_KEY}\\{VALUE}: {e}")
}

fn current(key: &HKEY) -> Result<Option<RegistryValue>, String> {
    match key.RegQueryValueEx(Some(VALUE)) {
        Ok(value) => Ok(Some(value)),
        Err(co::ERROR::FILE_NOT_FOUND) => Ok(None),
        Err(e) => Err(key_error(e)),
    }
}

fn owned(value: &RegistryValue, registration: &Startup) -> bool {
    matches!(value, RegistryValue::Sz(s) if s == &registration.command)
}

fn save(layout: &Layout, startup: &Startup) -> Result<(), String> {
    let bytes = serde_json::to_vec(startup).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > STARTUP_MAX {
        return Err("Windows sign-in settings exceed the size limit".into());
    }
    write_atomic(&layout.service_marker(), &bytes).map_err(|e| e.to_string())
}

/// Serialize enable, disable and launch (including recovery), independently of the install
/// lock. An update holds that lock while waiting for a newly started hub to answer.
fn service_lock() -> Result<HubLock, String> {
    // One Run value per user, shared by package and native installs. Older uninstallers
    // reject unknown files inside the program directory, including a persistent lock.
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("LOCALAPPDATA is not set to an absolute path")?
        .join("CatalyData");
    crate::sys::fs::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("service.lock");
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match lock::acquire(&path).map_err(|e| e.to_string())? {
            LockOutcome::Acquired(guard) => return Ok(guard),
            LockOutcome::Held { .. } if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(25));
            }
            LockOutcome::Held { .. } => return Err("Windows startup is being changed".into()),
        }
    }
}

fn register(layout: &Layout, unit: &Unit<'_>) -> Result<Startup, String> {
    if unit.command != layout.installed_command() {
        return Err("Windows sign-in must point to the installed command".into());
    }
    verified_binary(layout)?;
    let command = registration(layout)?;
    let previous = read(layout)?;
    let key = HKEY::CURRENT_USER
        .RegCreateKeyEx(
            RUN_KEY,
            None,
            co::REG_OPTION::NON_VOLATILE,
            co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
            None,
        )
        .map_err(key_error)?
        .0;
    if let Some(value) = current(&key)?
        && !previous
            .as_ref()
            .is_some_and(|s| owned(&value, s) && s.command == command)
    {
        return Err(format!(
            "HKCU\\{RUN_KEY}\\{VALUE} is not owned by this installation"
        ));
    }
    let dirs = PATH_ENV
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|v| ((*name).to_string(), v)))
        .collect();
    let startup = Startup {
        command: command.clone(),
        path: unit.path.into(),
        env_file: unit.env_file.to_path_buf(),
        credentials: unit.credentials.to_vec(),
        dirs,
        activation: previous.map_or_default(|s| s.activation),
    };
    save(layout, &startup)?;
    key.RegSetValueEx(Some(VALUE), RegistryValue::Sz(command))
        .map_err(key_error)?;
    Ok(startup)
}

pub(crate) fn enable(
    layout: &Layout,
    unit: &Unit<'_>,
    running: Option<u32>,
) -> Result<PathBuf, String> {
    if layout.package.is_some() {
        crate::sys::fs::ensure_private_dir(&layout.root).map_err(|e| e.to_string())?;
    }
    let _guard = service_lock()?;
    let startup = register(layout, unit)?;
    if running.is_none() || instance(&startup.activation)?.is_none() {
        activate(layout, startup, running)?;
    }
    Ok(layout.service_marker())
}

pub(crate) fn refresh(layout: &Layout, unit: &Unit<'_>) -> Result<Option<PathBuf>, String> {
    let _guard = service_lock()?;
    if read(layout)?.is_none() {
        return Ok(None);
    }
    register(layout, unit)?;
    Ok(Some(layout.service_marker()))
}

pub(crate) fn register_onboarding(layout: &Layout, unit: &Unit<'_>) -> Result<(), String> {
    let _guard = service_lock()?;
    register(layout, unit).map(drop)
}

pub(crate) fn adopt_registered(layout: &Layout, pid: u32) -> Result<(), String> {
    let _guard = service_lock()?;
    let startup = registered(layout, None)?;
    if instance(&startup.activation)?.is_none() {
        activate(layout, startup, Some(pid))?;
    }
    Ok(())
}

/// Uninstall already excludes a live or starting hub.
pub(crate) fn disable(layout: &Layout) -> impl Future<Output = Result<Option<PathBuf>, String>> {
    disable_after_stop(layout, std::future::ready(Ok(())))
}

pub(crate) async fn disable_after_stop(
    layout: &Layout,
    stop: impl Future<Output = Result<(), String>>,
) -> Result<Option<PathBuf>, String> {
    if !layout
        .service_marker()
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        return Ok(None);
    }
    let guard = service_lock()?;
    let Some(startup) = read(layout)? else {
        return Ok(None);
    };
    if startup.command != registration(layout)? {
        return Err("the Windows sign-in entry names a different installation".into());
    }
    stop.await?;
    match HKEY::CURRENT_USER.RegOpenKeyEx(
        Some(RUN_KEY),
        co::REG_OPTION::default(),
        co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
    ) {
        Ok(key) => {
            if let Some(value) = current(&key)? {
                if !owned(&value, &startup) {
                    return Err(format!(
                        "HKCU\\{RUN_KEY}\\{VALUE} was replaced; it was not removed"
                    ));
                }
                key.RegDeleteValue(Some(VALUE)).map_err(key_error)?;
            }
        }
        Err(co::ERROR::FILE_NOT_FOUND) => {}
        Err(e) => return Err(key_error(e)),
    }
    let path = layout.service_marker();
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    // A pending retry may be waiting for this same lock. Let it observe the revocation
    // and release its mapped image before an uninstall hands control to npm or Bun.
    drop(guard);
    if let Some(monitor) = instance(&startup.activation)?
        && monitor
            .WaitForSingleObject(Some(7_000))
            .map_err(|e| e.to_string())?
            != co::WAIT::OBJECT_0
    {
        return Err("startup was disabled but the Windows supervisor is still exiting".into());
    }
    Ok(Some(path))
}

pub(crate) fn start_registered(layout: &Layout) -> Result<(), String> {
    let _guard = service_lock()?;
    let startup = registered(layout, None)?;
    // Rollback selects the previous binary before asking us to start it. Releases
    // before 0.2.17 only understand the direct `hub` launch.
    if layout.package.is_none()
        && layout
            .current_version()
            .and_then(|v| crate::sys::release::Version::parse(&v))
            .is_some_and(|v| v.core < (0, 2, 17))
    {
        return spawn_hub(layout, &startup).map(drop);
    }
    activate(layout, startup, None)
}

fn registration_present(layout: &Layout, startup: &Startup) -> Result<bool, String> {
    let key = match HKEY::CURRENT_USER.RegOpenKeyEx(
        Some(RUN_KEY),
        co::REG_OPTION::default(),
        co::KEY::QUERY_VALUE,
    ) {
        Ok(key) => key,
        Err(co::ERROR::FILE_NOT_FOUND) => return Ok(false),
        Err(e) => return Err(key_error(e)),
    };
    Ok(startup.command == registration(layout)?
        && current(&key)?.is_some_and(|value| owned(&value, startup)))
}

fn registered(layout: &Layout, activation: Option<&str>) -> Result<Startup, String> {
    let startup = read(layout)?.ok_or("Windows sign-in startup has not been enabled")?;
    if activation.is_some_and(|id| id.is_empty() || id != startup.activation) {
        return Err("this Windows startup has been superseded".into());
    }
    if !registration_present(layout, &startup)? {
        return Err("the Windows sign-in entry was removed or replaced".into());
    }
    Ok(startup)
}

fn verified_binary(layout: &Layout) -> Result<PathBuf, String> {
    if let Some(package) = &layout.package {
        package.check_image()?;
        return Ok(package.binary());
    }
    // Includes the uninstall tombstone and the stable facade's receipt.
    install::check_links(layout)?;
    let version = layout
        .current_version()
        .ok_or("there is no active release")?;
    let record = layout
        .record(&version)
        .ok_or_else(|| format!("version {version} has no record"))?;
    if record.target != crate::sys::release::TARGET {
        return Err(format!("version {version} is for a different platform"));
    }
    install::verify_files(layout, &record)?;
    Ok(layout.binary_of(&version))
}

fn environment(startup: &Startup) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in PASS_ENV {
        if let Ok(value) = std::env::var(name) {
            env.insert(name.to_ascii_uppercase(), value);
        }
    }
    env.insert("PATH".into(), startup.path.clone());
    for (name, value) in &startup.dirs {
        if PATH_ENV.contains(&name.as_str()) {
            env.insert(name.clone(), value.clone());
        }
    }
    env
}

fn hub_environment(startup: &Startup) -> Result<BTreeMap<String, String>, String> {
    let bytes = read_private(&startup.env_file, ENV_FILE_MAX)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} is missing", startup.env_file.display()))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let mut env = environment(startup);
    env.insert(ACTIVATION.into(), startup.activation.clone());
    for line in text.lines() {
        if let Some((name, value)) = line.split_once('=')
            && startup.credentials.iter().any(|key| key == name)
            && plain_value(value)
        {
            env.entry(name.to_ascii_uppercase())
                .or_insert_with(|| value.to_owned());
        }
    }
    Ok(env)
}

/// Credential values travel only in the hub's environment block.
fn spawn(binary: &Path, arg: &str, env: BTreeMap<String, String>) -> Result<Child, String> {
    Command::new(binary)
        .arg(arg)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0200) // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        .spawn()
        .map_err(|e| format!("Windows service launch failed: {e}"))
}

fn hub_lock(startup: &Startup) -> Result<PathBuf, String> {
    Paths::resolve(
        |name| {
            if name == "LOCALAPPDATA" {
                return std::env::var_os(name);
            }
            startup
                .dirs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, value)| value.into())
        },
        0,
    )
    .map(|paths| paths.lock_file())
    .map_err(|e| e.to_string())
}

fn running(path: &Path) -> Result<bool, String> {
    match lock::is_held(path) {
        Ok(held) => Ok(held),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// The wizard can enable startup after starting the hub. Bind the monitor to the exact
/// installed process, including its creation time, before crossing the process boundary.
fn process(pid: u32) -> Result<Option<(CloseHandleGuard<HPROCESS>, String)>, String> {
    let handle = match HPROCESS::OpenProcess(
        co::PROCESS::QUERY_LIMITED_INFORMATION | co::PROCESS::SYNCHRONIZE,
        false,
        pid,
    ) {
        Ok(handle) => handle,
        Err(co::ERROR::INVALID_PARAMETER) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let (created, _, _, _) = handle.GetProcessTimes().map_err(|e| e.to_string())?;
    Ok(Some((handle, format!("{pid}:{}", u64::from(created)))))
}

fn instance(identity: &str) -> Result<Option<CloseHandleGuard<HPROCESS>>, String> {
    if identity.is_empty() {
        return Ok(None);
    }
    let pid = identity
        .split_once(':')
        .and_then(|(pid, _)| pid.parse().ok())
        .ok_or("invalid Windows process identity")?;
    Ok(process(pid)?.and_then(|(handle, actual)| (actual == identity).then_some(handle)))
}

/// Caller holds the service lock. A duplicate start must not invalidate the live monitor.
fn activate(layout: &Layout, mut startup: Startup, adopt: Option<u32>) -> Result<(), String> {
    let live = running(&hub_lock(&startup)?)?;
    if live && adopt.is_none() {
        return Ok(());
    }
    if !live && adopt.is_some() {
        return Err("the running hub ended before sign-in startup was enabled".into());
    }
    let binary = verified_binary(layout)?;
    let mut env = environment(&startup);
    if let Some(pid) = adopt {
        let (handle, id) = process(pid)?.ok_or("the hub exited before supervision started")?;
        let image = handle
            .QueryFullProcessImageName(co::PROCESS_NAME::WIN32)
            .map_err(|e| e.to_string())?;
        if std::fs::canonicalize(image).map_err(|e| e.to_string())?
            != binary.canonicalize().map_err(|e| e.to_string())?
        {
            return Err("the running hub is not the active installation".into());
        }
        env.insert(ADOPT.into(), id);
    }
    // The child needs this lock to read its own activation. Failure to publish leaves
    // it with no authority to run a hub.
    let monitor = spawn(&binary, SUPERVISE_ARG, env)?;
    let (_, id) = process(monitor.id())?.ok_or("the Windows supervisor exited at startup")?;
    startup.activation = id;
    save(layout, &startup)
}

pub(crate) fn supervised() -> bool {
    std::env::var_os(ACTIVATION).is_some()
}

/// Called under the hub lock, before opening the store or accepting requests. The original
/// Windows facade is never replaced and starts `hub` directly, even after an upgrade.
pub(crate) fn check_activation() -> Result<(), String> {
    if supervised() {
        let layout = Layout::of_running()?;
        let id = std::env::var(ACTIVATION).map_err(|e| e.to_string())?;
        registered(&layout, Some(&id))?;
        let monitor = instance(&id)?.ok_or("the Windows supervisor exited during startup")?;
        if monitor
            .WaitForSingleObject(Some(0))
            .map_err(|e| e.to_string())?
            != co::WAIT::TIMEOUT
        {
            return Err("the Windows supervisor exited during startup".into());
        }
        return Ok(());
    }
    // A standalone hub can use explicit XDG homes without an installed program layout.
    let Ok(layout) = Layout::of_running() else {
        return Ok(());
    };
    if !layout.service_marker().exists() || !layout.installed() {
        return Ok(());
    }
    let binary = layout.hub_command();
    if install::running_exe()?
        .canonicalize()
        .map_err(|e| e.to_string())?
        != binary.canonicalize().map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let _guard = service_lock()?;
    let Some(startup) = read(&layout)? else {
        return Ok(());
    };
    if !registration_present(&layout, &startup)? {
        return Ok(());
    }
    let local = Paths::from_env().map_err(|e| e.to_string())?.lock_file();
    if hub_lock(&startup)? == local {
        activate(&layout, startup, Some(std::process::id()))?;
    }
    Ok(())
}

/// Do not release the service lock into the gap before the child takes the hub lock.
/// Disable can then either stop a live hub or remove the marker before a launch.
fn spawn_hub(layout: &Layout, startup: &Startup) -> Result<Option<Child>, String> {
    let path = hub_lock(startup)?;
    if running(&path)? {
        return Ok(None);
    }
    let mut child = spawn(&verified_binary(layout)?, "hub", hub_environment(startup)?)?;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until && matches!(running(&path), Ok(false)) {
        if !matches!(child.try_wait(), Ok(None)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(Some(child))
}

fn wait_hub(handle: &HPROCESS) -> Result<i32, String> {
    if handle
        .WaitForSingleObject(None)
        .map_err(|e| e.to_string())?
        != co::WAIT::OBJECT_0
    {
        return Err("could not wait for the installed hub".into());
    }
    handle
        .GetExitCodeProcess()
        .map(u32::cast_signed)
        .map_err(|e| e.to_string())
}

/// The launcher never waits here. Only this detached supervisor owns the child's handle,
/// and no command retaining the hub's credential values survives the spawn.
pub(crate) fn supervise() -> Result<(), String> {
    let layout = Layout::of_running()?;
    let (_, id) = process(std::process::id())?.ok_or("cannot identify the Windows supervisor")?;
    let mut existing = std::env::var(ADOPT).ok();
    let mut retries = 0;
    loop {
        let started = Instant::now();
        let guard = service_lock()?;
        let startup = registered(&layout, Some(&id))?;
        let code = if let Some(identity) = existing.take() {
            let handle = instance(&identity)?.ok_or("the hub process exited or was replaced")?;
            drop(guard);
            wait_hub(&handle)?
        } else {
            let Some(mut child) = spawn_hub(&layout, &startup)? else {
                return Ok(());
            };
            drop(guard);
            child
                .wait()
                .map_err(|e| e.to_string())?
                .code()
                .ok_or("no Windows exit code")?
        };
        let Some(delay) = recovery_delay(code, started.elapsed(), &mut retries) else {
            return Ok(());
        };
        std::thread::sleep(delay);
    }
}

/// Request the usual orderly stop. A supervised hub returns RESTART to its supervisor.
pub(crate) fn restart() -> std::future::Ready<Option<Result<(), String>>> {
    std::future::ready(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::ensure_private_dir;
    use crate::sys::fs::tests::scratch;
    use crate::sys::install::{BINARY, EXTENSION, Record};
    use crate::sys::release::{TARGET, sha256};

    const EXIT: &str = "CATALY_SERVICE_TEST_EXIT";

    #[test]
    fn monitor_child() {
        if let Ok(code) = std::env::var(EXIT) {
            std::process::exit(code.parse().unwrap());
        }
    }

    #[test]
    fn adopted_handle_reports_crash_and_clean_exit_and_rejects_pid_reuse() {
        for code in [70, 0] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sys::service::windows::tests::monitor_child"])
                .env(EXIT, code.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let (_, identity) = process(child.id()).unwrap().unwrap();
            let handle = instance(&identity).unwrap().unwrap();
            assert!(instance(&format!("{identity}0")).unwrap().is_none());
            assert_eq!(wait_hub(&handle).unwrap(), code);
            assert_eq!(child.wait().unwrap().code(), Some(code));
            assert_eq!(
                recovery_delay(code, Duration::ZERO, &mut 0).is_some(),
                code != 0
            );
        }
    }

    #[test]
    fn recovery_rereads_private_credentials_and_rejects_revoked_or_duplicate_starts() {
        let dir = scratch("windows-service");
        let layout = Layout {
            root: dir.to_path_buf(),
            command: dir.join(BINARY),
            extension: dir.join(EXTENSION),
            package: None,
        };
        let state = dir.join("state");
        let startup = Startup {
            command: "first".into(),
            path: String::new(),
            env_file: dir.join("service.env"),
            credentials: vec!["TEST_KEY".into()],
            dirs: vec![("XDG_STATE_HOME".into(), state.display().to_string())],
            activation: "10:20".into(),
        };
        save(&layout, &startup).unwrap();
        assert!(registered(&layout, Some("10:21")).is_err());
        for key in ["initial", "rotated"] {
            let contents = format!("TEST_KEY={key}\nOTHER_KEY=ignored\n");
            write_atomic(&startup.env_file, contents.as_bytes()).unwrap();
            assert!(!environment(&startup).contains_key("TEST_KEY"));
            let env = hub_environment(&startup).unwrap();
            assert_eq!(env.get("TEST_KEY").map(String::as_str), Some(key));
            assert!(!env.contains_key("OTHER_KEY"));
        }
        std::fs::remove_file(&startup.env_file).unwrap();
        assert!(hub_environment(&startup).is_err());
        ensure_private_dir(&state.join("cataly")).unwrap();
        let LockOutcome::Acquired(_hub) = lock::acquire(&hub_lock(&startup).unwrap()).unwrap()
        else {
            unreachable!();
        };
        assert!(spawn_hub(&layout, &startup).unwrap().is_none());
        std::fs::remove_file(layout.service_marker()).unwrap();
        assert!(registered(&layout, Some("10:20")).is_err());
    }

    #[test]
    fn recovery_rechecks_selected_image_hash_and_uninstall_receipt() {
        let dir = scratch("windows-service-release");
        let root = dir.join("program");
        let layout = Layout {
            command: root.join("bin").join(BINARY),
            root,
            extension: dir.join("omp/extensions").join(EXTENSION),
            package: None,
        };
        ensure_private_dir(&layout.root).unwrap();
        install::clear_staging(&layout).unwrap();
        for version in ["1.0.0", "2.0.0"] {
            let release = layout.version_dir(version);
            ensure_private_dir(&release).unwrap();
            write_atomic(&release.join(BINARY), version.as_bytes()).unwrap();
            write_atomic(&release.join(EXTENSION), b"bridge").unwrap();
            layout
                .write_record(&Record {
                    version: version.into(),
                    commit: "test".into(),
                    target: TARGET.into(),
                    binary_sha256: sha256(version.as_bytes()),
                    extension_sha256: sha256(b"bridge"),
                    source: "test".into(),
                    installed_ms: 0,
                    role: "kept".into(),
                })
                .unwrap();
            install::switch(&layout, version).unwrap();
            assert_eq!(verified_binary(&layout).unwrap(), layout.binary_of(version));
        }
        write_atomic(&layout.binary_of("2.0.0"), b"corrupt").unwrap();
        assert!(verified_binary(&layout).is_err());
        install::switch(&layout, "1.0.0").unwrap();
        assert_eq!(verified_binary(&layout).unwrap(), layout.binary_of("1.0.0"));
        write_atomic(&layout.root.join("uninstalling"), b"1-2-3").unwrap();
        assert!(verified_binary(&layout).is_err());
    }
}
