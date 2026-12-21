// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! `--help` prints the full usage to stdout and succeeds; a missing or unknown command fails with
//! the usage (or a pointer to `--help`) on stderr.

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_lantern-pdf-cli");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn help_flags_print_full_usage_to_stdout() {
    for args in [&["--help"][..], &["-h"], &["help"], &["render", "--help"], &["check", "-h"]] {
        let out = run(args);
        assert!(out.status.success(), "{args:?} exited {:?}", out.status);
        let stdout = text(&out.stdout);
        // Per-command options, not just the command list.
        assert!(stdout.contains("lantern-pdf-cli render <file.pdf> --page N"), "{args:?}: {stdout}");
        assert!(stdout.contains("--every N"), "{args:?}: {stdout}");
        assert!(out.stderr.is_empty(), "{args:?}: {}", text(&out.stderr));
    }
}

#[test]
fn no_command_fails_with_usage_on_stderr() {
    let out = run(&[]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).contains("lantern-pdf-cli render <file.pdf> --page N"));
}

/// `mcp` is listed only when the build has it (`--no-default-features` leaves it out).
#[test]
fn usage_lists_mcp_only_when_built_with_it() {
    let out = run(&["--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(stdout.contains("lantern-pdf-cli mcp"), cfg!(feature = "mcp"), "{stdout}");
    assert_eq!(stdout.contains("--compact"), cfg!(feature = "mcp"), "{stdout}");
    // The lines around it are still there.
    assert!(stdout.contains("lantern-pdf-cli run    --script steps.json"), "{stdout}");
    assert!(stdout.contains("lantern-pdf-cli ui     --control PORT"), "{stdout}");
}

/// Automation is confined to the working directory unless a root is named, and the usage says
/// so instead of implying that leaving the roots out denies nothing.
#[test]
fn usage_says_automation_defaults_to_the_working_directory() {
    let stdout = text(&run(&["--help"]).stdout);
    assert!(stdout.contains("[--root DIR | --unrestricted]"), "{stdout}");
    assert!(stdout.contains("run and batch read and write only inside --root DIR, or the working directory"), "{stdout}");
    if cfg!(feature = "mcp") {
        assert!(stdout.contains("with no root flag, the agent's tools read and write only inside the"), "{stdout}");
    }
}

#[cfg(not(feature = "mcp"))]
#[test]
fn mcp_without_the_feature_says_it_was_left_out() {
    let out = run(&["mcp"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("without the `mcp` feature"), "{stderr}");
}

#[test]
fn unknown_command_names_it_and_points_to_help() {
    let out = run(&["frobnicate"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("unknown command 'frobnicate'"), "{stderr}");
    assert!(stderr.contains("lantern-pdf-cli --help"), "{stderr}");
}

/// The issue link in `--help` is the one `--version` prints, and `--password` is documented for
/// every command that opens a file that may be encrypted.
#[test]
fn usage_has_one_issue_url_and_documents_password_everywhere() {
    let help = text(&run(&["--help"]).stdout);
    let version = text(&run(&["--version"]).stdout);
    assert!(help.contains("https://github.com/Bluetwinklez/lantern-pdf/issues"), "{help}");
    assert!(version.contains("https://github.com/Bluetwinklez/lantern-pdf/issues"), "{version}");
    assert!(!help.contains("Bluetwinklez/lantern/issues"), "{help}");
    for command in ["edit", "combine", "extract", "split"] {
        let block: String = help
            .lines()
            .skip_while(|l| !l.starts_with(&format!("lantern-pdf-cli {command}")))
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(block.contains("--password PW"), "{command}: {block}");
    }
}
