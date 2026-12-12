use std::env;
use std::io::Write as _;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use winsafe::{self as win, co, prelude::*};

#[path = "onboarding.rs"]
mod onboarding;
#[path = "wizard.rs"]
mod wizard;

const TITLE: &str = "Cataly Setup";
const BOOTSTRAP: &str = include_str!(concat!(env!("OUT_DIR"), "/install.ps1"));
// Set by build-windows-setup.ps1. No executable arguments can change the predetermined
// release tag, fixture directory or keys. The bootstrap owns all verification.
const ARGUMENTS: Option<&str> = option_env!("CATALY_SETUP_ARGUMENTS");
const FIXTURE: bool = option_env!("CATALY_SETUP_FIXTURE_BOOTSTRAP").is_some();
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DRIVER: &str = "try {
    $source = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
    $ErrorActionPreference = 'Stop'
    & ([ScriptBlock]::Create($source.ReadToEnd()))
    exit 0
} catch {
    $message = [Text.Encoding]::UTF8.GetBytes($_.Exception.Message + [Environment]::NewLine)
    [Console]::OpenStandardError().Write($message, 0, $message.Length)
    exit 1
}";

type Installation = Result<String, String>;

fn install() -> Installation {
    let arguments =
        ARGUMENTS.ok_or("This Setup does not have a release tag. Download a released copy.")?;
    let system = PathBuf::from(
        win::GetSystemDirectory()
            .map_err(|err| format!("Cannot locate Windows PowerShell: {err}"))?,
    );
    // Pin Windows PowerShell 5.1 to its inbox modules so an inherited PowerShell 7
    // PSModulePath cannot shadow Microsoft.PowerShell.Utility (e.g. Get-FileHash).
    let modules = system.join(r"WindowsPowerShell\v1.0\Modules");
    let mut child = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            DRIVER,
        ])
        .env("PSModulePath", modules)
        .current_dir(&system)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Cannot run Windows PowerShell: {err}"))?;

    // Pass the unchanged script over a private pipe, not a temporary executable
    // file or a command line whose length limits the bootstrap's size.
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("Windows PowerShell input pipe is missing"))
        .and_then(|mut input| {
            writeln!(
                input,
                "& {{\n{}\n}} {arguments}",
                BOOTSTRAP.trim_start_matches('\u{feff}')
            )
        });
    let reply = child
        .wait_with_output()
        .map_err(|err| format!("Cannot get the install result: {err}"))?;
    let out = String::from_utf8_lossy(&reply.stdout);
    if !reply.status.success() {
        let error = String::from_utf8_lossy(&reply.stderr);
        if error.trim().is_empty() && out.trim().is_empty() {
            return Err(format!(
                "The signed installer returned {} without an explanation.",
                reply.status
            ));
        }
        return Err(format!("{}\n{}", error.trim(), out.trim())
            .trim()
            .to_owned());
    }
    sent.map_err(|err| format!("Cannot send the signed installer bootstrap: {err}"))?;
    Ok(out.into_owned())
}

pub(super) fn run() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let silent = match args.next() {
        None => false,
        Some(arg) if arg.eq_ignore_ascii_case("/silent") && args.next().is_none() => true,
        Some(_) => return ExitCode::FAILURE,
    };
    let result =
        if win::GetNativeSystemInfo().wProcessorArchitecture != co::PROCESSOR_ARCHITECTURE::AMD64 {
            Err("Cataly Setup requires x64 Windows.".into())
        } else if silent {
            install()
        } else {
            match wizard::run() {
                Ok(Some(Err(_))) => return ExitCode::FAILURE,
                Ok(Some(result)) => result,
                Ok(None) => return ExitCode::from(2),
                Err(err) => Err(format!("Cannot run the setup window: {err}")),
            }
        };
    match result {
        Ok(output) => {
            if silent {
                let _ = std::io::stdout().write_all(output.as_bytes());
            } else if FIXTURE {
                let _ = win::HWND::NULL.MessageBox(
                    "The signed Cataly fixture installed successfully.",
                    TITLE,
                    co::MB::ICONINFORMATION,
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            if silent {
                let _ = writeln!(std::io::stderr(), "{error}");
            } else {
                let _ = win::HWND::NULL.MessageBox(
                    &error,
                    "Cataly Setup could not install",
                    co::MB::ICONERROR,
                );
            }
            ExitCode::FAILURE
        }
    }
}
