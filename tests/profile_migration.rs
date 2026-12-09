//! The upgraded hub imports the old profile before its lead can read instructions.

#![allow(clippy::unwrap_used, clippy::panic)]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use support::TestHub;

const PROFILE: &str = "# Owner notes\r\n\r\n- Ship on 금요일.  ";
const OLD_INSTRUCTIONS: &str = "Keep the owner's existing instructions exactly.  ";

fn hub_with_prompt_reader(lead: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "turns", Some(""));
    let reader = hub.root.join("read-prompt");
    fs::write(
        &reader,
        format!(
            "#!/bin/sh\n\
             if [ -n \"$CATALY_LAUNCH\" ]; then\n\
               for arg in \"$@\"; do\n\
                 case \"$arg\" in\n\
                   --append-system-prompt=*)\n\
                     cat \"${{arg#*=}}\" > '{root}/prompt.tmp' || exit 1\n\
                     mv '{root}/prompt.tmp' '{root}/prompt-seen' || exit 1;;\n\
                 esac\n\
               done\n\
             fi\n\
             exec '{omp}' \"$@\"\n",
            root = hub.root.display(),
            omp = omp.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&reader, fs::Permissions::from_mode(0o700)).unwrap();
    hub.write_config(&format!("[omp]\npath = \"{}\"\n{lead}", reader.display()));
    fs::create_dir_all(hub.state().join("files/profile")).unwrap();
    for dir in [hub.state(), hub.state().join("files")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    hub.private_file("state/cataly/profile.md", PROFILE);
    hub.private_file(
        "state/cataly/files/profile/archive.md",
        "Archival decision.\n",
    );
    hub
}

fn seen_prompt(hub: &TestHub) -> String {
    hub.until(Duration::from_secs(20), || {
        if hub.json(&["chat", "status", "--json"])["phase"] != "live" {
            return None;
        }
        fs::read_to_string(hub.root.join("prompt-seen")).ok()
    })
}

fn assert_originals(hub: &TestHub) {
    assert_eq!(
        fs::read_to_string(hub.state().join("profile.md")).unwrap(),
        PROFILE
    );
    assert_eq!(
        fs::read_to_string(hub.state().join("files/profile/archive.md")).unwrap(),
        "Archival decision.\n"
    );
}

fn assert_import(prompt: &str) {
    assert!(prompt.ends_with(PROFILE), "old profile bytes were changed");
    assert_eq!(prompt.matches(PROFILE).count(), 1, "profile imported twice");
}

#[test]
fn existing_instructions_remain_at_their_configured_path_and_are_imported_once() {
    let mut hub = hub_with_prompt_reader("[lead]\nmodel = 'fake/primary'\n");
    let target = hub.private_file("owner-instructions.md", OLD_INSTRUCTIONS);
    let link = hub.root.join("instructions-link.md");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let config_file = hub.config_path();
    let original_config = fs::read_to_string(&config_file).unwrap().replace(
        "[lead]\n",
        &format!(
            "[lead]\ninstructions = '{}' # keep this path\n",
            link.display()
        ),
    );
    hub.write_config(&original_config);

    hub.start();
    let first = seen_prompt(&hub);
    assert!(first.starts_with(OLD_INSTRUCTIONS));
    assert_import(&first);
    assert_eq!(fs::read_to_string(&target).unwrap(), first);
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&config_file).unwrap(), original_config);
    assert_originals(&hub);
    assert!(hub.stop().success());

    // Later owner edits to the configured file should not prompt a new import on restart.
    fs::write(
        &target,
        "An updated prompt, intentionally without the old notes.",
    )
    .unwrap();
    fs::remove_file(hub.root.join("prompt-seen")).unwrap();
    hub.start();
    assert_eq!(
        seen_prompt(&hub),
        "An updated prompt, intentionally without the old notes."
    );
    assert_originals(&hub);
    assert!(hub.stop().success());
}

#[test]
fn managed_instructions_are_configured_even_after_interrupted_publication() {
    let mut hub =
        hub_with_prompt_reader("['lead'] # keep\r\n'model' = 'fake/primary' # selected\r\n");
    let config_file = hub.config_path();
    let original_config = fs::read_to_string(&config_file).unwrap();
    let instructions = fs::canonicalize(hub.state())
        .unwrap()
        .join("lead-instructions.md");

    if cfg!(debug_assertions) {
        use std::os::unix::process::ExitStatusExt;
        hub.env.push((
            "CATALY_FAULT".into(),
            PathBuf::from("profile_import_published"),
        ));
        hub.child = Some(hub.spawn_hub());
        let exit = hub.wait_exit(Duration::from_secs(5));
        assert_eq!(
            exit.signal(),
            Some(6),
            "expected the post-publication abort"
        );
        hub.env.retain(|(key, _)| key != "CATALY_FAULT");
        assert_eq!(fs::read_to_string(&config_file).unwrap(), original_config);
        assert!(!hub.root.join("prompt-seen").exists());
        assert_import(&fs::read_to_string(&instructions).unwrap());
    }

    hub.start();
    let first = seen_prompt(&hub);
    assert_import(&first);
    assert_eq!(fs::read_to_string(&instructions).unwrap(), first);
    assert_eq!(
        fs::metadata(&instructions).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let expected = original_config.replace(
        "'model' =",
        &format!("instructions = \"{}\"\r\n'model' =", instructions.display()),
    );
    assert_eq!(fs::read_to_string(&config_file).unwrap(), expected);
    assert_originals(&hub);
    assert!(hub.stop().success());

    fs::remove_file(hub.root.join("prompt-seen")).unwrap();
    hub.start();
    assert_eq!(seen_prompt(&hub), first);
    assert_eq!(fs::read_to_string(&config_file).unwrap(), expected);
    assert!(hub.stop().success());
}

#[test]
fn enabling_the_lead_by_reload_imports_into_missing_configured_instructions() {
    let mut hub = hub_with_prompt_reader("");
    hub.start();
    assert!(!hub.root.join("prompt-seen").exists());
    let target = hub.root.join("new-instructions.md");
    let config = fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}\n[lead]\nmodel = 'fake/primary'\ninstructions = '{}'\n",
        target.display(),
    ));
    let reloaded = hub.cli(&["config", "reload"]);
    assert!(reloaded.status.success(), "{reloaded:?}");
    assert_import(&fs::read_to_string(&target).unwrap());
    // Start normally instead of waiting for the existing autostart sweep after a reload. The sweep
    // can win the race and this start is then refused; either way the lead must come up live with
    // the imported prompt, which `seen_prompt` waits for.
    hub.cli(&["chat", "start"]);
    assert_import(&seen_prompt(&hub));
    assert_originals(&hub);
    assert!(hub.stop().success());
    let imported = fs::read_to_string(&target).unwrap();
    hub.start();
    assert_eq!(seen_prompt(&hub), imported);
    assert!(hub.stop().success());
}
