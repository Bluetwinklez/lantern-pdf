// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Office documents (Word, Excel, PowerPoint, OpenDocument, RTF) to PDF through an installed
//! LibreOffice, run as a separate process: the "LibreOffice sidecar" of
//! `docs/file-format-parity.md`. Lantern PDF never parses these formats itself.
//!
//! Detection ([`is_office`]) is pure and works everywhere. Conversion ([`office_to_pdf`]) runs
//! only on desktop builds: each run gets its own temporary folder and a fresh LibreOffice
//! profile with macros and untrusted links turned off, and is stopped after [`TIMEOUT`]. Where
//! the system offers one, LibreOffice runs without network access: in a network namespace of its
//! own on Linux (bubblewrap, or `unshare`), under a `sandbox-exec` profile on macOS. A sandbox
//! that doesn't work on this machine is skipped, and `LANTERN_PDF_SOFFICE_SANDBOX=off` turns it
//! off. Conversions run without a wrapper on Windows or when none is selected, with a notice.

use crate::CreateError;

/// File extensions of the Office documents converted through LibreOffice.
pub const OFFICE_EXTENSIONS: &[&str] = &[
    // Word and Writer
    "doc", "docx", "docm", "dot", "dotx", "dotm", "odt", "ott", "rtf", //
    // Excel and Calc
    "xls", "xlsx", "xlsm", "xlt", "xltx", "xltm", "ods", "ots", //
    // PowerPoint and Impress
    "ppt", "pptx", "pptm", "pot", "potx", "potm", "pps", "ppsx", "ppsm", "odp", "otp",
];

/// The OLE compound-file signature of Office 97–2003 files (`.doc`, `.xls`, `.ppt`).
const OLE: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// The longest a conversion may run before LibreOffice is stopped. A fresh profile costs a
/// few seconds on its own; large spreadsheets take longer.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The largest PDF read back from LibreOffice.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const MAX_PDF: u64 = 512 * 1024 * 1024;

/// `name`'s extension as it appears in [`OFFICE_EXTENSIONS`], if it is one.
fn office_extension(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    OFFICE_EXTENSIONS.iter().copied().find(|e| ext.eq_ignore_ascii_case(e))
}

/// Whether `bytes` named `name` is an Office document: an Office extension, and the bytes start
/// like one (an OLE compound file, a ZIP package as OOXML and OpenDocument are, or RTF).
pub fn is_office(name: &str, bytes: &[u8]) -> bool {
    office_extension(name).is_some() && (bytes.starts_with(OLE) || bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"{\\rtf"))
}

/// Convert the Office document `bytes` named `name` to PDF bytes with LibreOffice.
#[cfg(target_arch = "wasm32")]
pub fn office_to_pdf(name: &str, _bytes: &[u8]) -> Result<Vec<u8>, CreateError> {
    Err(CreateError::Office(format!("{name}: this file needs to be converted to PDF in the desktop app")))
}

/// Convert the Office document `bytes` named `name` to PDF bytes with LibreOffice.
#[cfg(not(target_arch = "wasm32"))]
pub fn office_to_pdf(name: &str, bytes: &[u8]) -> Result<Vec<u8>, CreateError> {
    office_to_pdf_cancellable(name, bytes, &|| false)
}

/// Convert on a desktop worker, stopping the converter's process tree on cancellation.
#[cfg(not(target_arch = "wasm32"))]
pub fn office_to_pdf_cancellable(name: &str, bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, CreateError> {
    office_to_pdf_reporting(name, bytes, cancelled, &|| eprintln!("The document converter ran without a sandbox."))
}

/// Convert on a desktop worker and report when the converter runs without a sandbox.
#[cfg(not(target_arch = "wasm32"))]
pub fn office_to_pdf_reporting(
    name: &str,
    bytes: &[u8],
    cancelled: &dyn Fn() -> bool,
    on_unsandboxed: &dyn Fn(),
) -> Result<Vec<u8>, CreateError> {
    if cancelled() {
        return Err(cancelled_error(name));
    }
    let program = native::libreoffice().ok_or_else(|| {
        CreateError::Office(format!(
            "{name}: the required document converter isn't installed; convert this file to PDF before opening it"
        ))
    })?;
    let sandbox = native::sandbox();
    native::convert_capped(&program, name, bytes, TIMEOUT, MAX_PDF, cancelled, (sandbox.as_ref(), on_unsandboxed))
}

#[cfg(not(target_arch = "wasm32"))]
fn cancelled_error(name: &str) -> CreateError {
    CreateError::Office(format!("{name}: conversion cancelled"))
}

/// Where LibreOffice is installed, if it is: `LANTERN_PDF_SOFFICE`, then the usual install
/// folders, then absolute folders on the `PATH`.
#[cfg(not(target_arch = "wasm32"))]
pub fn libreoffice() -> Option<std::path::PathBuf> {
    native::libreoffice()
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{CreateError, office_extension};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// The program names LibreOffice installs on the `PATH`.
    #[cfg(windows)]
    const PATH_NAMES: &[&str] = &["soffice.exe"];
    #[cfg(not(windows))]
    const PATH_NAMES: &[&str] = &["soffice", "libreoffice"];

    pub(super) fn libreoffice() -> Option<PathBuf> {
        let defaults = default_locations(&|key| std::env::var_os(key));
        candidates(std::env::var_os("LANTERN_PDF_SOFFICE"), std::env::var_os("PATH"), defaults)
            .into_iter()
            .filter_map(|p| std::path::absolute(p).ok())
            .find(|p| p.is_file())
    }

    /// Where to look, in order: the override, absolute defaults, then absolute `PATH` folders.
    pub(super) fn candidates(override_path: Option<OsString>, path: Option<OsString>, defaults: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = override_path.filter(|p| !p.is_empty()).map(PathBuf::from).into_iter().collect();
        out.extend(defaults.into_iter().filter(|p| p.is_absolute()));
        if let Some(path) = path {
            for dir in std::env::split_paths(&path).filter(|dir| dir.is_absolute()) {
                out.extend(PATH_NAMES.iter().map(|name| dir.join(name)));
            }
        }
        out
    }

    /// The usual install locations, given a way to read environment variables.
    #[cfg(windows)]
    pub(super) fn default_locations(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
        ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
            .iter()
            .filter_map(|key| env(key))
            .map(|dir| PathBuf::from(dir).join("LibreOffice").join("program").join("soffice.exe"))
            .collect()
    }

    /// The usual install locations, given a way to read environment variables.
    #[cfg(target_os = "macos")]
    pub(super) fn default_locations(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
        let app = Path::new("LibreOffice.app/Contents/MacOS/soffice");
        let mut out = vec![Path::new("/Applications").join(app)];
        out.extend(env("HOME").map(|home| PathBuf::from(home).join("Applications").join(app)));
        out
    }

    /// The usual install locations, given a way to read environment variables.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn default_locations(_env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
        [
            "/usr/bin/soffice",
            "/usr/bin/libreoffice",
            "/usr/local/bin/soffice",
            "/usr/local/bin/libreoffice",
            "/usr/lib/libreoffice/program/soffice",
            "/opt/libreoffice/program/soffice",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    }

    /// A program that runs another without network access: `program args… <converter> …`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct Sandbox {
        pub(super) program: PathBuf,
        pub(super) args: Vec<OsString>,
        pub(super) bind_work: bool,
    }

    impl Sandbox {
        /// The command that runs `inner` inside the sandbox; its arguments follow.
        pub(super) fn wrap(&self, inner: &Path, work: Option<&Path>) -> Command {
            let mut command = Command::new(&self.program);
            command.args(&self.args);
            if let Some(work) = work.filter(|_| self.bind_work) {
                command.arg("--bind").arg(work).arg(work).arg("--chdir").arg(work);
                command.env("TMPDIR", work);
            }
            command.arg(inner);
            command
        }
    }

    /// The macOS sandbox profile: everything LibreOffice does normally, except reaching or
    /// listening on an IP address (local pipes and Unix sockets stay usable).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) const MACOS_PROFILE: &str =
        r#"(version 1)(allow default)(deny network-outbound (remote ip "*:*"))(deny network-inbound (local ip "*:*"))"#;

    /// The sandboxes to try, best first, given a way to find a program by name. On Linux, a
    /// network namespace with nothing in it: bubblewrap, then `unshare` (both need user
    /// namespaces, which some systems turn off; the probe finds out).
    #[cfg(target_os = "linux")]
    pub(super) fn sandbox_candidates(find: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Sandbox> {
        let os = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        let mut out = Vec::new();
        if let Some(program) = find("bwrap") {
            out.push(Sandbox {
                program,
                args: os(&["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-net", "--die-with-parent"]),
                bind_work: true,
            });
        }
        if let Some(program) = find("unshare") {
            out.push(Sandbox { program, args: os(&["--user", "--map-current-user", "--net", "--"]), bind_work: false });
        }
        out
    }

    /// The sandboxes to try, best first: the system's `sandbox-exec` with [`MACOS_PROFILE`].
    #[cfg(target_os = "macos")]
    pub(super) fn sandbox_candidates(_find: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Sandbox> {
        vec![Sandbox {
            program: PathBuf::from("/usr/bin/sandbox-exec"),
            args: vec![OsString::from("-p"), OsString::from(MACOS_PROFILE)],
            bind_work: false,
        }]
    }

    /// No sandbox wrapper here: LibreOffice runs as it always has.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn sandbox_candidates(_find: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Sandbox> {
        Vec::new()
    }

    /// `name` in the system's own program folders, then in an absolute folder of `path`.
    pub(super) fn find_program(name: &str, path: Option<OsString>) -> Option<PathBuf> {
        let folders: Vec<PathBuf> = path.map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        ["/usr/bin", "/bin"].map(PathBuf::from).into_iter().chain(folders).map(|dir| dir.join(name)).find(|p| p.is_absolute() && p.is_file())
    }

    /// Whether a sandbox was asked for: anything but `off` (or `0`, `false`, `no`) in
    /// `LANTERN_PDF_SOFFICE_SANDBOX`.
    pub(super) fn sandbox_wanted(setting: Option<OsString>) -> bool {
        setting.is_none_or(|v| !["off", "0", "false", "no"].iter().any(|off| v.to_string_lossy().trim().eq_ignore_ascii_case(off)))
    }

    /// Whether `sandbox` works here: it runs `true` and that succeeds.
    pub(super) fn sandbox_works(sandbox: &Sandbox) -> bool {
        let Some(probe) = find_program("true", None) else { return false };
        let work = if sandbox.bind_work {
            let Ok(work) = WorkDir::new() else { return false };
            Some(work)
        } else {
            None
        };
        let mut command = sandbox.wrap(&probe, work.as_ref().map(|work| work.0.as_path()));
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        matches!(run_limited(command, Duration::from_secs(10), None), Ok(Run::Exited(status)) if status.success())
    }

    /// The sandbox conversions run in: the first candidate that works, found once per run.
    pub(super) fn sandbox() -> Option<Sandbox> {
        static CHOSEN: std::sync::OnceLock<Option<Sandbox>> = std::sync::OnceLock::new();
        if !sandbox_wanted(std::env::var_os("LANTERN_PDF_SOFFICE_SANDBOX")) {
            return None;
        }
        CHOSEN
            .get_or_init(|| {
                let path = std::env::var_os("PATH");
                sandbox_candidates(&|name| find_program(name, path.clone())).into_iter().find(sandbox_works)
            })
            .clone()
    }

    /// The fresh profile's settings: no macros at all, no links to untrusted locations, and
    /// linked content in Writer and Calc documents (sections, files, external data) never
    /// updated on load, so a document can't make LibreOffice fetch from the network or a share.
    /// The two `Link` settings number "Never" differently (Writer.xcs: 0 Always, 1 On request,
    /// 2 Never; Calc.xcs: 0 Always, 1 Never, 2 On request). Impress has no such setting.
    pub(super) const PROFILE_SETTINGS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Writer/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>2</value></prop></item>
<item oor:path="/org.openoffice.Office.Calc/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>1</value></prop></item>
</oor:items>
"#;

    /// A private temporary folder, removed (with everything in it) when dropped.
    pub(super) struct WorkDir(pub(super) PathBuf);

    impl WorkDir {
        pub(super) fn new() -> std::io::Result<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let dir = std::path::absolute(std::env::temp_dir())?.join(format!("lantern-pdf-office-{}-{n}-{nanos}", std::process::id()));
            // Not recursive: a folder that already exists is not ours. Owner-only on Unix, where the
            // temporary folder is shared: the document and its PDF are not for other users.
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for WorkDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `path` as a `file://` URL, which `-env:UserInstallation` takes.
    pub(super) fn file_url(path: &Path) -> String {
        let path = path.to_string_lossy().replace('\\', "/");
        let mut url = String::from("file://");
        // A Windows path (`C:/…`) needs the third slash a Unix path already starts with.
        if !path.starts_with('/') {
            url.push('/');
        }
        for b in path.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
                url.push(char::from(b));
            } else {
                url.push_str(&format!("%{b:02X}"));
            }
        }
        url
    }

    pub(super) enum Run {
        Exited(ExitStatus),
        TimedOut,
        Cancelled,
        /// The watched folder grew past its limit while the command ran.
        TooLarge,
    }

    /// The bytes in the files directly inside `dir` (LibreOffice writes its one output there).
    /// Anything unreadable counts as nothing, and the sum saturates. Each size is read from the
    /// file itself: on Windows a directory listing keeps the old size while a process still
    /// has the file open for writing.
    pub(super) fn folder_size(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .filter_map(|entry| std::fs::symlink_metadata(entry.path()).ok())
            .filter(|meta| meta.is_file())
            .fold(0u64, |sum, meta| sum.saturating_add(meta.len()))
    }

    /// Run `command` to completion, killing it and every process it started once `timeout`
    /// passes, or once the files in `watch`'s folder add up to more than its limit (so a
    /// document that converts to an enormous PDF can't fill the disk before it is checked).
    /// `soffice` hands the conversion to its own child, `soffice.bin`, which would
    /// otherwise outlive the kill, holding the profile folder and its memory.
    pub(super) fn run_limited(command: Command, timeout: Duration, watch: Option<(&Path, u64)>) -> std::io::Result<Run> {
        run_limited_until(command, timeout, watch, &|| false, &|| {})
    }

    pub(super) fn run_limited_until(
        mut command: Command,
        timeout: Duration,
        watch: Option<(&Path, u64)>,
        cancelled: &dyn Fn() -> bool,
        on_start: &dyn Fn(),
    ) -> std::io::Result<Run> {
        if cancelled() {
            return Ok(Run::Cancelled);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own process group, so the whole group can be stopped together.
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        on_start();
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(Run::Exited(status)),
                Ok(None) => {}
                Err(error) => {
                    kill_tree(&mut child);
                    return Err(error);
                }
            }
            if cancelled() {
                kill_tree(&mut child);
                return Ok(Run::Cancelled);
            }
            if watch.is_some_and(|(dir, limit)| folder_size(dir) > limit) {
                kill_tree(&mut child);
                return Ok(Run::TooLarge);
            }
            if start.elapsed() >= timeout {
                kill_tree(&mut child);
                return Ok(Run::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kill `child` and every process it started, then reap it.
    fn kill_tree(child: &mut Child) {
        #[cfg(unix)]
        {
            use rustix::process::{Pid, Signal, kill_process_group};
            // The group `process_group(0)` made has the child's id.
            if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // `/T` walks the tree from the child's id, so it runs while the child is still alive.
            // Windows' own copy, not whatever `taskkill` the PATH finds first.
            let taskkill = std::env::var_os("SystemRoot")
                .map_or_else(|| PathBuf::from("taskkill.exe"), |root| PathBuf::from(root).join("System32").join("taskkill.exe"));
            let _ = Command::new(taskkill)
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                // CREATE_NO_WINDOW, as for LibreOffice itself.
                .creation_flags(0x0800_0000)
                .status();
        }
        // The child itself, if the tree kill couldn't reach it.
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Convert with the LibreOffice at `program`, giving up after `timeout`.
    #[cfg(test)]
    pub(super) fn convert_with(program: &Path, name: &str, bytes: &[u8], timeout: Duration) -> Result<Vec<u8>, CreateError> {
        convert_capped(program, name, bytes, timeout, super::MAX_PDF, &|| false, (sandbox().as_ref(), &|| {}))
    }

    /// The output folder is watched while LibreOffice runs, and the finished file is checked again.
    pub(super) fn convert_capped(
        program: &Path,
        name: &str,
        bytes: &[u8],
        timeout: Duration,
        max_pdf: u64,
        cancelled: &dyn Fn() -> bool,
        (sandbox, on_unsandboxed): (Option<&Sandbox>, &dyn Fn()),
    ) -> Result<Vec<u8>, CreateError> {
        let too_large = || format!("the converted PDF is larger than {} MB", max_pdf / (1024 * 1024));
        let failed = |why: String| CreateError::Office(format!("{name}: {why}"));
        let ext = office_extension(name).ok_or_else(|| failed("this document format isn't supported".into()))?;
        let work = WorkDir::new().map_err(|e| failed(format!("couldn't make a temporary folder: {e}")))?;
        // A fixed input name: the document's own name never reaches LibreOffice's command line.
        let input = work.0.join(format!("document.{ext}"));
        let profile = work.0.join("profile");
        let out = work.0.join("out");
        let prepared = std::fs::write(&input, bytes)
            .and_then(|()| std::fs::create_dir_all(profile.join("user")))
            .and_then(|()| std::fs::write(profile.join("user").join("registrymodifications.xcu"), PROFILE_SETTINGS))
            .and_then(|()| std::fs::create_dir(&out));
        prepared.map_err(|e| failed(format!("couldn't prepare the conversion: {e}")))?;

        // A sandbox wrapper would start even without the converter: say so as for no sandbox.
        if let Err(e) = std::fs::metadata(program) {
            return Err(failed(format!("couldn't start the document converter: {e}")));
        }
        let mut command = match sandbox {
            Some(sandbox) => sandbox.wrap(program, Some(&work.0)),
            None => Command::new(program),
        };
        command
            .arg(format!("-env:UserInstallation={}", file_url(&profile)))
            .args(["--headless", "--invisible", "--nologo", "--norestore", "--nodefault", "--nolockcheck", "--convert-to", "pdf", "--outdir"])
            .arg(&out)
            .arg(&input)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: no console window flashes up during the conversion.
            command.creation_flags(0x0800_0000);
        }
        let started = std::cell::Cell::new(false);
        let run = run_limited_until(command, timeout, Some((&out, max_pdf)), cancelled, &|| started.set(true));
        if sandbox.is_none() && started.get() {
            on_unsandboxed();
        }
        let status = match run {
            Ok(Run::Exited(status)) => status,
            Ok(Run::Cancelled) => return Err(super::cancelled_error(name)),
            Ok(Run::TooLarge) => return Err(failed(format!("{}; the document converter was stopped", too_large()))),
            Ok(Run::TimedOut) => return Err(failed(format!("the document converter took longer than {} seconds and was stopped", timeout.as_secs()))),
            Err(e) => return Err(failed(format!("couldn't start the document converter: {e}"))),
        };
        if cancelled() {
            return Err(super::cancelled_error(name));
        }
        let pdf = out.join("document.pdf");
        let size = match std::fs::metadata(&pdf) {
            Ok(meta) => meta.len(),
            Err(_) if !status.success() => return Err(failed(format!("the document converter couldn't convert it ({status})"))),
            Err(_) => return Err(failed("the document converter didn't produce a PDF; the file may be damaged or password-protected".into())),
        };
        if size > max_pdf {
            return Err(failed(too_large()));
        }
        let bytes = std::fs::read(&pdf).map_err(|e| failed(format!("couldn't read the converted PDF: {e}")))?;
        if !bytes.starts_with(b"%PDF-") {
            return Err(failed("the document converter's output isn't a PDF".into()));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCX_HEAD: &[u8] = b"PK\x03\x04\x14\x00\x06\x00";

    #[test]
    fn office_files_are_recognised_by_extension_and_signature() {
        assert!(is_office("Report.docx", DOCX_HEAD));
        assert!(is_office("SHEET.XLSX", DOCX_HEAD));
        assert!(is_office("deck.odp", DOCX_HEAD));
        assert!(is_office("old.doc", OLE));
        assert!(is_office("old.ppt", &[OLE, b"rest"].concat()));
        assert!(is_office("letter.rtf", b"{\\rtf1\\ansi"));
        // Word saves RTF under .doc too.
        assert!(is_office("letter.doc", b"{\\rtf1\\ansi"));
    }

    #[test]
    fn other_files_are_not_office_documents() {
        // The right signature with another extension, or an Office name with other bytes.
        assert!(!is_office("archive.zip", DOCX_HEAD));
        assert!(!is_office("Report.docx", b"%PDF-1.7"));
        assert!(!is_office("Report.docx", b"plain text"));
        assert!(!is_office("Report.docx", b""));
        assert!(!is_office("docx", DOCX_HEAD));
        assert!(!is_office("", DOCX_HEAD));
        // A multi-byte name never splits a character.
        assert!(!is_office("résumé.dócx", DOCX_HEAD));
        assert!(is_office("résumé.docx", DOCX_HEAD));
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use super::super::native::*;
        use super::DOCX_HEAD;
        use std::ffi::OsString;
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        #[test]
        fn file_urls_escape_spaces_and_keep_drive_letters() {
            assert_eq!(file_url(Path::new("/tmp/a b/profile")), "file:///tmp/a%20b/profile");
            assert_eq!(file_url(Path::new(r"C:\Users\Jo Ann\profile")), "file:///C:/Users/Jo%20Ann/profile");
            assert_eq!(file_url(Path::new("/tmp/é")), "file:///tmp/%C3%A9");
        }

        #[test]
        fn the_override_comes_first_then_the_defaults_then_absolute_path_entries() {
            let work = WorkDir::new().unwrap();
            let default = work.0.join("default").join("soffice");
            let path_dir = work.0.join("path");
            let path = std::env::join_paths([Path::new("relative"), &path_dir]).unwrap();
            let found = candidates(Some(OsString::from("custom/soffice")), Some(path), vec![default.clone()]);
            assert_eq!(found[0], PathBuf::from("custom/soffice"));
            assert_eq!(found[1], default);
            assert!(found[2..].iter().all(|p| p.starts_with(&path_dir)));
            assert!(!found[2..].is_empty());
            // An empty override is no override.
            assert_eq!(candidates(Some(OsString::new()), None, Vec::new()), Vec::<PathBuf>::new());
        }

        #[test]
        fn default_locations_read_only_the_given_environment() {
            let found = default_locations(&|_| None);
            assert!(found.iter().all(|p| p.is_absolute()), "{found:?}");
        }

        /// Each setting the fresh profile makes, as (path, property, value).
        fn profile_settings() -> Vec<(&'static str, &'static str, &'static str)> {
            let between = |s: &'static str, start: &str, end: &str| s.split_once(start).and_then(|(_, rest)| rest.split_once(end)).map(|(v, _)| v);
            PROFILE_SETTINGS
                .split("<item ")
                .skip(1)
                .filter_map(|item| {
                    Some((between(item, "oor:path=\"", "\"")?, between(item, "oor:name=\"", "\"")?, between(item, "<value>", "</value>")?))
                })
                .collect()
        }

        #[test]
        fn the_profile_turns_off_macros_and_never_updates_links() {
            let settings = profile_settings();
            let scripting = "/org.openoffice.Office.Common/Security/Scripting";
            assert!(settings.contains(&(scripting, "DisableMacrosExecution", "true")), "{settings:?}");
            assert!(settings.contains(&(scripting, "MacroSecurityLevel", "3")), "{settings:?}");
            assert!(settings.contains(&(scripting, "BlockUntrustedRefererLinks", "true")), "{settings:?}");
            // "Never" is 2 for Writer but 1 for Calc (Writer.xcs and Calc.xcs); Writer's 1 is
            // its default, "On request".
            assert!(settings.contains(&("/org.openoffice.Office.Writer/Content/Update", "Link", "2")), "{settings:?}");
            assert!(settings.contains(&("/org.openoffice.Office.Calc/Content/Update", "Link", "1")), "{settings:?}");
            assert_eq!(settings.len(), 5, "{settings:?}");
        }

        #[test]
        fn a_missing_converter_is_an_error_not_a_crash() {
            let missing = std::env::temp_dir().join("lantern-pdf-no-such-soffice").join("soffice");
            let error = convert_with(&missing, "Report.docx", DOCX_HEAD, Duration::from_secs(5)).unwrap_err();
            assert!(error.to_string().contains("couldn't start the document converter"), "{error}");
        }

        #[test]
        fn a_converter_that_makes_no_pdf_is_reported() {
            // This test binary stands in for LibreOffice: it rejects the arguments and exits
            // without writing anything.
            let program = std::env::current_exe().unwrap();
            let error = convert_with(&program, "Report.docx", DOCX_HEAD, Duration::from_secs(60)).unwrap_err();
            assert!(error.to_string().contains("the document converter couldn't convert it"), "{error}");
        }

        #[test]
        fn an_unsandboxed_run_returns_a_notice_even_if_conversion_fails() {
            let program = std::env::current_exe().unwrap();
            let notices = std::cell::Cell::new(0);
            let result = convert_capped(
                &program,
                "Report.docx",
                DOCX_HEAD,
                Duration::from_secs(60),
                super::super::MAX_PDF,
                &|| false,
                (None, &|| notices.set(notices.get() + 1)),
            );
            assert!(result.is_err(), "the test executable doesn't produce a PDF");
            assert_eq!(notices.get(), 1);
        }

        #[test]
        fn a_converter_that_hangs_is_stopped() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", "office::tests::native::sleeps_for_a_minute", "--nocapture"]);
            command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            let started = std::time::Instant::now();
            assert!(matches!(run_limited(command, Duration::from_millis(500), None), Ok(Run::TimedOut)));
            assert!(started.elapsed() < Duration::from_secs(30));
        }

        #[test]
        fn cancelling_a_running_converter_stops_it_before_the_timeout() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", "office::tests::native::sleeps_for_a_minute"]);
            command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            let checked = std::cell::Cell::new(false);
            let started = std::time::Instant::now();
            let outcome = run_limited_until(command, Duration::from_secs(60), None, &|| checked.replace(true), &|| {});
            assert!(matches!(outcome, Ok(Run::Cancelled)));
            assert!(started.elapsed() < Duration::from_secs(30));
        }

        /// The stand-in for a LibreOffice that never finishes (run only by the test above).
        #[test]
        #[ignore]
        fn sleeps_for_a_minute() {
            std::thread::sleep(Duration::from_secs(60));
        }

        /// Where the stand-ins below write their heartbeat.
        const HEARTBEAT: &str = "LANTERN_PDF_TEST_OFFICE_HEARTBEAT";

        /// This test binary run as one of its own ignored tests, with the heartbeat file set.
        fn stand_in(test: &str, heartbeat: &Path) -> std::process::Command {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", test, "--nocapture"]).env(HEARTBEAT, heartbeat);
            command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            command
        }

        /// `soffice` starts `soffice.bin` as its own child: a timeout must stop both, or the
        /// child keeps running, holding the profile folder.
        #[test]
        fn a_timeout_stops_the_processes_the_converter_started() {
            let work = WorkDir::new().unwrap();
            let heartbeat = work.0.join("heartbeat");
            let parent = stand_in("office::tests::native::starts_a_child_that_keeps_beating", &heartbeat);
            assert!(matches!(run_limited(parent, Duration::from_secs(5), None), Ok(Run::TimedOut)));
            let beats = || std::fs::metadata(&heartbeat).map_or(0, |m| m.len());
            // A killed process may take a moment to go.
            std::thread::sleep(Duration::from_millis(300));
            let after_kill = beats();
            assert!(after_kill > 0, "the grandchild started and was beating before the timeout");
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(beats(), after_kill, "the grandchild was stopped with its parent");
        }

        /// The stand-in for `soffice`: starts [`beats_until_stopped`] and waits (run only by the
        /// test above).
        #[test]
        #[ignore]
        fn starts_a_child_that_keeps_beating() {
            let Some(heartbeat) = std::env::var_os(HEARTBEAT) else { return };
            let mut child = stand_in("office::tests::native::beats_until_stopped", Path::new(&heartbeat)).spawn().unwrap();
            std::thread::sleep(Duration::from_secs(60));
            let _ = child.kill();
            let _ = child.wait();
        }

        /// The stand-in for `soffice.bin`: appends to the heartbeat file every 50 ms for a minute.
        #[test]
        #[ignore]
        fn beats_until_stopped() {
            use std::io::Write;
            let Some(heartbeat) = std::env::var_os(HEARTBEAT) else { return };
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(heartbeat).unwrap();
            for _ in 0..1200 {
                file.write_all(b".").unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Where the stand-in below writes.
        const FILL_DIR: &str = "LANTERN_PDF_TEST_OFFICE_FILL_DIR";

        /// A converter that writes without end is stopped as soon as its output passes the
        /// limit, not after it has run out its time.
        #[test]
        fn a_converter_whose_output_grows_past_the_limit_is_stopped() {
            let work = WorkDir::new().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", "office::tests::native::writes_without_end", "--nocapture"]).env(FILL_DIR, &work.0);
            command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            let limit = 256 * 1024;
            let started = std::time::Instant::now();
            let run = run_limited(command, Duration::from_secs(60), Some((&work.0, limit)));
            assert!(matches!(run, Ok(Run::TooLarge)), "stopped for size, not for time");
            assert!(started.elapsed() < Duration::from_secs(30), "stopped long before the timeout");
            // A killed process may take a moment to go; after that nothing is written.
            std::thread::sleep(Duration::from_millis(300));
            let after_kill = folder_size(&work.0);
            assert!(after_kill > limit, "the stand-in had written past the limit");
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(folder_size(&work.0), after_kill, "the converter was stopped");
        }

        /// The stand-in for a LibreOffice that fills the disk: 64 KiB every 10 ms for a minute
        /// (run only by the test above).
        #[test]
        #[ignore]
        fn writes_without_end() {
            use std::io::Write;
            let Some(dir) = std::env::var_os(FILL_DIR) else { return };
            let mut file = std::fs::File::create(Path::new(&dir).join("document.pdf")).unwrap();
            let chunk = vec![0u8; 64 * 1024];
            for _ in 0..6000 {
                file.write_all(&chunk).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn a_sandbox_runs_the_converter_after_its_own_arguments() {
            let sandbox = Sandbox { program: PathBuf::from("/usr/bin/wrapper"), args: vec![OsString::from("--no-net")], bind_work: false };
            let command = sandbox.wrap(Path::new("/opt/soffice"), None);
            assert_eq!(command.get_program().to_string_lossy(), "/usr/bin/wrapper");
            let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert_eq!(args, ["--no-net", "/opt/soffice"]);
        }

        #[test]
        fn the_sandbox_can_be_turned_off() {
            assert!(sandbox_wanted(None));
            assert!(sandbox_wanted(Some(OsString::from("on"))));
            for off in ["off", "OFF", " 0 ", "false", "no"] {
                assert!(!sandbox_wanted(Some(OsString::from(off))), "{off:?}");
            }
        }

        #[test]
        fn a_sandbox_that_cannot_start_is_not_used() {
            let missing = Sandbox {
                program: std::env::temp_dir().join("lantern-pdf-no-such-sandbox").join("wrapper"),
                args: Vec::new(),
                bind_work: false,
            };
            assert!(!sandbox_works(&missing));
            assert_eq!(find_program("lantern-pdf-no-such-program", None), None);
        }

        #[cfg(unix)]
        #[test]
        fn find_program_prefers_system_directories_over_path() {
            let work = WorkDir::new().unwrap();
            let shadow = work.0.join("sh");
            std::fs::write(&shadow, []).unwrap();
            let path = std::env::join_paths([&work.0]).unwrap();
            let found = find_program("sh", Some(path.clone())).unwrap();
            assert_eq!(found, find_program("sh", None).unwrap());
            assert_ne!(found, shadow);
            let fallback = work.0.join("lantern-pdf-test-wrapper");
            std::fs::write(&fallback, []).unwrap();
            assert_eq!(find_program("lantern-pdf-test-wrapper", Some(path)), Some(fallback));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn linux_sandboxes_take_the_network_away() {
            let found = sandbox_candidates(&|name| Some(PathBuf::from("/usr/bin").join(name)));
            let programs: Vec<PathBuf> = found.iter().map(|s| s.program.clone()).collect();
            assert_eq!(programs, [PathBuf::from("/usr/bin/bwrap"), PathBuf::from("/usr/bin/unshare")]);
            let has = |s: &Sandbox, arg: &str| s.args.iter().any(|a| a == arg);
            assert!(has(&found[0], "--unshare-net") && has(&found[0], "--die-with-parent"));
            let command = found[0].wrap(Path::new("/opt/soffice"), Some(Path::new("/tmp/work")));
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(
                args,
                [
                    "--ro-bind", "/", "/", "--dev", "/dev", "--unshare-net", "--die-with-parent",
                    "--bind", "/tmp/work", "/tmp/work", "--chdir", "/tmp/work", "/opt/soffice",
                ].map(std::ffi::OsStr::new),
            );
            assert!(has(&found[1], "--net") && has(&found[1], "--user"));
            assert!(sandbox_candidates(&|_| None).is_empty(), "nothing to wrap with: no sandbox");
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn the_macos_sandbox_denies_ip_networking() {
            let found = sandbox_candidates(&|_| None);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].program, PathBuf::from("/usr/bin/sandbox-exec"));
            assert_eq!(found[0].args.first().map(|a| a.to_string_lossy().into_owned()).as_deref(), Some("-p"));
            assert!(MACOS_PROFILE.contains("(allow default)"));
            assert!(MACOS_PROFILE.contains("(deny network-outbound (remote ip"));
            assert!(MACOS_PROFILE.contains("(deny network-inbound (local ip"));
        }

        /// Where a sandbox is chosen, the converter still runs inside it: this test binary stands
        /// in for LibreOffice and is reported as one that made no PDF, not as one that couldn't start.
        #[test]
        fn a_converter_runs_inside_the_chosen_sandbox() {
            let Some(sandbox) = sandbox() else {
                eprintln!("skipped: no sandbox works here");
                return;
            };
            assert!(sandbox_works(&sandbox));
            let program = std::env::current_exe().unwrap();
            let error = convert_with(&program, "Report.docx", DOCX_HEAD, Duration::from_secs(60)).unwrap_err();
            assert!(!error.to_string().contains("couldn't start"), "{error}");
        }

        #[test]
        fn a_folder_that_cannot_be_read_counts_as_empty() {
            assert_eq!(folder_size(&std::env::temp_dir().join("lantern-pdf-no-such-folder")), 0);
        }

        /// The temporary folder holds a confidential document and its PDF: on Unix only the owner
        /// may enter it.
        #[cfg(unix)]
        #[test]
        fn the_temporary_folder_is_private_to_its_owner() {
            use std::os::unix::fs::PermissionsExt;
            let work = WorkDir::new().unwrap();
            let mode = std::fs::metadata(&work.0).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        }

        #[test]
        fn temporary_folders_are_removed_with_their_contents() {
            let work = WorkDir::new().unwrap();
            let other = WorkDir::new().unwrap();
            assert_ne!(work.0, other.0);
            let dir = work.0.clone();
            std::fs::create_dir_all(dir.join("profile").join("user")).unwrap();
            std::fs::write(dir.join("document.docx"), DOCX_HEAD).unwrap();
            drop(work);
            assert!(!dir.exists());
        }

        /// A real conversion, when LibreOffice is installed (skipped otherwise).
        #[test]
        fn libreoffice_converts_a_document_when_installed() {
            let Some(program) = super::super::libreoffice() else {
                eprintln!("skipped: LibreOffice isn't installed");
                return;
            };
            let rtf = b"{\\rtf1\\ansi{\\fonttbl\\f0\\fswiss Helvetica;}\\f0\\pard Hello from Lantern PDF.\\par}";
            let pdf = convert_with(&program, "hello.rtf", rtf, super::super::TIMEOUT).unwrap();
            assert!(pdf.starts_with(b"%PDF-"));
        }
    }
}
