// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
#[cfg(feature = "mcp")]
use super::options::MCP_OPTIONS;
use super::options::{RUN_OPTIONS, flag, positional, validate_options};
#[cfg(feature = "mcp")]
use super::{Arc, Path, Write, automation_args};
use super::{CliError, stdout_line};

// ---- automation --------------------------------------------------------------------------------

/// The flag that lifts the default confinement to the working directory.
pub(crate) const UNRESTRICTED: &str = "--unrestricted";

/// An automation session for `run`, `batch` or `mcp`, confined to `--root DIR` when given and
/// otherwise to the working directory. `--unrestricted` opts out of that default.
pub(crate) fn automation(args: &[String]) -> Result<lantern_pdf_automation::Automation, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the working directory: {e}; pass --root DIR or {UNRESTRICTED}"))?;
    automation_in(args, &cwd, false)
}

/// [`automation`] with the working directory given. `other_roots` says the session is confined
/// already (the `mcp` read and write roots), so the working directory is not imposed on top.
pub(crate) fn automation_in(args: &[String], cwd: &std::path::Path, other_roots: bool) -> Result<lantern_pdf_automation::Automation, String> {
    let unrestricted = args.iter().any(|a| a == UNRESTRICTED);
    let a = lantern_pdf_automation::Automation::new();
    match flag(args, "--root") {
        Some(_) if unrestricted => Err(format!("{UNRESTRICTED} cannot be combined with --root")),
        Some(root) => a.with_root(root).map_err(|e| format!("--root {root}: {e}")),
        None if unrestricted || other_roots => Ok(a),
        None => a.with_root(cwd).map_err(|e| format!("the working directory {}: {e}; pass --root DIR or {UNRESTRICTED}", cwd.display())),
    }
}

pub(crate) fn tools() -> Result<(), CliError> {
    let list: Vec<serde_json::Value> = lantern_pdf_automation::tools()
        .iter()
        .map(|t| serde_json::json!({ "name": t.name, "description": t.description, "read_only": t.read_only, "command": t.command, "input_schema": t.input_schema }))
        .collect();
    stdout_line(format_args!("{}", serde_json::to_string_pretty(&list).unwrap_or_default()))?;
    Ok(())
}

/// Print a tool's result: JSON as JSON; images go to `--out` (or are summarised). The image is
/// written like a tool's own output, so `--root` confines it too.
pub(crate) fn print_output(
    auto: &lantern_pdf_automation::Automation,
    content: Vec<lantern_pdf_automation::Content>,
    out: Option<&str>,
) -> Result<(), CliError> {
    for c in content {
        match c {
            lantern_pdf_automation::Content::Json(v) => stdout_line(format_args!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()))?,
            lantern_pdf_automation::Content::Png { data, width, height } => match out {
                Some(path) => {
                    let written = auto.write_output(path, &data).map_err(|e| e.to_string())?;
                    stdout_line(format_args!("{}", serde_json::json!({ "image": written.to_string_lossy(), "width": width, "height": height })))?;
                }
                None => stdout_line(format_args!("{}", png_summary(&data, width, height)))?,
            },
        }
    }
    Ok(())
}

/// What a PNG result is reported as when it isn't written to a file.
fn png_summary(data: &[u8], width: u32, height: u32) -> serde_json::Value {
    serde_json::json!({ "image": "png", "width": width, "height": height, "bytes": data.len(), "hint": "pass --out file.png to save it" })
}

/// A tool's result as JSON values, for the `--report` of a script. Same content as
/// [`print_output`], collected instead of printed.
fn output_values(
    auto: &lantern_pdf_automation::Automation,
    content: Vec<lantern_pdf_automation::Content>,
    out: Option<&str>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut values = Vec::new();
    for c in content {
        values.push(match c {
            lantern_pdf_automation::Content::Json(v) => v,
            lantern_pdf_automation::Content::Png { data, width, height } => match out {
                Some(path) => {
                    let written = auto.write_output(path, &data).map_err(|e| e.to_string())?;
                    serde_json::json!({ "image": written.to_string_lossy(), "width": width, "height": height })
                }
                None => png_summary(&data, width, height),
            },
        });
    }
    Ok(values)
}

/// Run a script and print one JSON document: per step its number, tool and `ok`/`error`/`skipped`
/// with the result or the message. The first failing step ends the run, as without `--report`;
/// the steps after it are listed as skipped and the exit status is the same.
fn run_script_report(auto: &mut lantern_pdf_automation::Automation, steps: &[serde_json::Value]) -> Result<(), CliError> {
    let mut report = Vec::with_capacity(steps.len());
    let mut failure: Option<String> = None;
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let tool = step["tool"].as_str();
        if failure.is_some() {
            report.push(serde_json::json!({ "step": n, "tool": tool, "status": "skipped" }));
            continue;
        }
        let outcome = match tool {
            None => Err(format!("step {n}: missing \"tool\"")),
            Some(t) => auto
                .call(t, &step["args"])
                .map_err(|e| e.to_string())
                .and_then(|content| output_values(auto, content, step["out"].as_str()))
                .map_err(|e| format!("step {n} ({t}): {e}")),
        };
        match outcome {
            Ok(result) => report.push(serde_json::json!({ "step": n, "tool": tool, "status": "ok", "result": result })),
            Err(message) => {
                report.push(serde_json::json!({ "step": n, "tool": tool, "status": "error", "error": message }));
                failure = Some(message);
            }
        }
    }
    let document = serde_json::json!({ "ok": failure.is_none(), "steps": report });
    stdout_line(format_args!("{}", serde_json::to_string_pretty(&document).unwrap_or_default()))?;
    failure.map_or(Ok(()), |message| Err(CliError::Message(message)))
}

pub(crate) fn run(args: &[String]) -> Result<(), CliError> {
    validate_options("run", args, RUN_OPTIONS)?;
    let report = args.iter().any(|a| a == "--report");
    if report && flag(args, "--script").is_none() {
        return Err("run: --report needs --script".to_string().into());
    }
    let mut auto = automation(args)?;
    if let Some(script) = flag(args, "--script") {
        let text = std::fs::read_to_string(script).map_err(|e| format!("{script}: {e}"))?;
        let steps: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| format!("{script}: {e}"))?;
        if report {
            return run_script_report(&mut auto, &steps);
        }
        for (i, step) in steps.iter().enumerate() {
            let tool = step["tool"].as_str().ok_or(format!("step {}: missing \"tool\"", i + 1))?;
            let content = auto.call(tool, &step["args"]).map_err(|e| format!("step {} ({tool}): {e}", i + 1))?;
            print_output(&auto, content, step["out"].as_str()).map_err(|e| match e {
                CliError::Message(message) => CliError::Message(format!("step {} ({tool}): {message}", i + 1)),
                stdout => stdout,
            })?;
        }
        return Ok(());
    }
    let tool = *positional(args, RUN_OPTIONS).first().ok_or("run: missing tool name (see `lantern-pdf-cli tools`)")?;
    let mut obj = serde_json::Map::new();
    for kv in positional(args, RUN_OPTIONS).iter().skip(1) {
        let (k, v) = kv.split_once('=').ok_or(format!("run: expected key=value, got {kv:?}"))?;
        let value = serde_json::from_str(v).unwrap_or_else(|_| serde_json::Value::String(v.to_string()));
        obj.insert(k.to_string(), value);
    }
    let content = auto.call(tool, &serde_json::Value::Object(obj)).map_err(|e| e.to_string())?;
    print_output(&auto, content, flag(args, "--out"))
}

/// Take `--automation-read-root` / `--automation-write-root` (each `--flag DIR` or `--flag=DIR`,
/// once) out of `args`, and open the roots, which must be existing folders. Returns the arguments
/// that are left. A malformed root flag is an error, never a root silently left out.
#[cfg(feature = "mcp")]
fn automation_roots(command: &str, args: &[String]) -> Result<(Option<Arc<lantern_pdf_automation::file_access::AutomationRoots>>, Vec<String>), String> {
    let mut found = automation_args::AutomationArgs::new(None, None);
    let mut left = Vec::new();
    let mut it = args.iter().cloned();
    while let Some(arg) = it.next() {
        if !found.consume(&arg, &mut it).map_err(|e| format!("{command}: {e}"))? {
            left.push(arg);
        }
    }
    let roots = lantern_pdf_automation::file_access::AutomationRoots::new(found.read_root.as_deref(), found.write_root.as_deref())
        .map_err(|e| format!("{command}: {e}"))?;
    Ok((roots, left))
}

#[cfg(feature = "mcp")]
pub(crate) fn mcp(args: &[String]) -> Result<(), CliError> {
    let (roots, args) = automation_roots("mcp", args)?;
    let args = args.as_slice();
    validate_options("mcp", args, MCP_OPTIONS)?;
    let compact = args.iter().any(|a| a == "--compact");
    if roots.is_some() && args.iter().any(|a| a == UNRESTRICTED) {
        return Err(format!("mcp: {UNRESTRICTED} cannot be combined with --automation-read-root or --automation-write-root").into());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("mcp: cannot read the working directory: {e}; pass --root DIR or {UNRESTRICTED}"))?;
    let mut auto = automation_in(args, &cwd, roots.is_some())?;
    if flag(args, "--root").is_none() && roots.is_none() {
        let note = if args.iter().any(|a| a == UNRESTRICTED) {
            format!("files not confined ({UNRESTRICTED})")
        } else {
            format!("files confined to the working directory {} (--root DIR to choose another)", cwd.display())
        };
        let _ = writeln!(std::io::stderr().lock(), "lantern-pdf-cli: {note}");
    }
    if let Some(roots) = roots {
        let show = |root: Option<&Path>| root.map_or_else(|| "none".to_string(), |r| r.display().to_string());
        let _ = writeln!(
            std::io::stderr().lock(),
            "lantern-pdf-cli: files confined: read root {}, write root {}",
            show(roots.read_root()),
            show(roots.write_root())
        );
        auto = auto.with_automation_roots(Some(roots));
    }
    let mut server = lantern_pdf_automation::mcp::McpServer::new(auto).with_compact(compact);
    let _ = writeln!(
        std::io::stderr().lock(),
        "lantern-pdf-cli: MCP server on stdio (protocol {}{}); close stdin to stop",
        lantern_pdf_automation::mcp::PROTOCOL_VERSIONS[0],
        if compact { ", compact tool list" } else { "" }
    );
    server.serve(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| CliError::Message(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cwd/` next to `outside/` (holding `secret.pdf`) in a fresh temporary folder.
    fn folders(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("lantern-pdf-cli-default-root-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("cwd")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside/secret.pdf"), b"%PDF-1.7\n").unwrap();
        base
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_owned()).collect()
    }

    fn blank_then_save(auto: &mut lantern_pdf_automation::Automation, path: &std::path::Path) -> Result<(), String> {
        auto.call("doc_create", &serde_json::json!({ "from": "blank", "width": 100, "height": 100 })).map_err(|e| e.to_string())?;
        auto.call("doc_save", &serde_json::json!({ "doc": 1, "path": path.to_string_lossy() })).map_err(|e| e.to_string())?;
        Ok(())
    }

    #[test]
    fn no_root_flag_confines_reads_and_writes_to_the_working_directory() {
        let base = folders("none");
        let cwd = base.join("cwd");
        let mut auto = automation_in(&[], &cwd, false).unwrap();
        let read = auto.call("doc_open", &serde_json::json!({ "path": base.join("outside/secret.pdf").to_string_lossy() }));
        let read = read.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(read.contains("is outside the allowed directory"), "{read}");
        let write = blank_then_save(&mut auto, &base.join("outside/written.pdf")).unwrap_err();
        assert!(write.contains("is outside the allowed directory"), "{write}");
        assert!(!base.join("outside/written.pdf").exists());
        // Inside the working directory, relative and absolute paths both work.
        let mut auto = automation_in(&[], &cwd, false).unwrap();
        blank_then_save(&mut auto, std::path::Path::new("inside.pdf")).unwrap();
        assert!(cwd.join("inside.pdf").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unrestricted_lifts_the_default_root() {
        let base = folders("unrestricted");
        let cwd = base.join("cwd");
        let mut auto = automation_in(&args(&[UNRESTRICTED]), &cwd, false).unwrap();
        blank_then_save(&mut auto, &base.join("outside/written.pdf")).unwrap();
        assert!(base.join("outside/written.pdf").is_file());
        auto.call("doc_open", &serde_json::json!({ "path": base.join("outside/written.pdf").to_string_lossy() })).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn other_roots_replace_the_default_and_unrestricted_conflicts_with_root() {
        let base = folders("other");
        let cwd = base.join("cwd");
        // The mcp read/write roots confine on their own; the working directory is not added.
        let mut auto = automation_in(&[], &cwd, true).unwrap();
        blank_then_save(&mut auto, &base.join("outside/other.pdf")).unwrap();
        let root = base.join("outside").to_string_lossy().into_owned();
        let err = automation_in(&args(&["--root", &root, UNRESTRICTED]), &cwd, false).err().unwrap_or_default();
        assert!(err.contains("cannot be combined with --root"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn run_and_batch_accept_the_flag() {
        assert!(RUN_OPTIONS.iter().any(|o| o.name == UNRESTRICTED && !o.takes_value));
        #[cfg(feature = "mcp")]
        assert!(MCP_OPTIONS.iter().any(|o| o.name == UNRESTRICTED && !o.takes_value));
    }
}
