//! P07 regression guard for direct blocking calls in the UI source tree.
//! The check matches direct calls and leaves job construction and completion out of its patterns.

use std::fs;
use std::path::Path;

// Each entry permits one occurrence of one call-site line, independent of its line number.
const ALLOW: &[(&str, &str)] = &[
    // Reads and merges already dispatched to workers.
    ("app/reload.rs", "None => (FileStamp::at(&read_path), std::fs::read(&read_path).map(Arc::new)),"),
    ("platform/open_worker.rs", "std::fs::read(path)"),
    ("platform/open_worker.rs", "Input::Path(path) => match std::fs::read(path) {"),
    ("tools/sign_ui/jobs.rs", "let bytes = std::fs::read(path).map_err(|e| format!(\"{path}: {e}\"))?;"),
    ("workflows/combine_ui/imports.rs", "let bytes = std::fs::read(path).map_err(|e| unread(&name, &e.to_string()))?;"),
    (
        "workflows/combine_ui/jobs.rs",
        "let by_group: HashMap<_, _> = unique.iter().map(|f| f.group).zip(Session::new().combine_field_conflicts(&sources, &passwords)).collect();",
    ),
    ("workflows/combine_ui/jobs.rs", "let bytes = output_session().combine_grouped(&sources, &groups, &passwords).map_err(|e| e.to_string())?;"),
    // Existing synchronous paths outside the workflow migrations covered by this guard.
    ("persist/recovery.rs", "match std::fs::read(&entry.path) {"),
    ("workflows/compare_ui.rs", "PanelAction::Report => match self.session.compare_report_of(old, new, &pages) {"),
    ("workflows/create_multiple_ui.rs", "let bytes = session.combine_each(sources)?;"),
    ("workflows/files.rs", "std::fs::read(p)"),
    ("workflows/files.rs", "match self.session.extract(id, &[p]) {"),
    ("workflows/files.rs", "match self.session.extract(id, &pages) {"),
    ("workflows/files.rs", "match app.session.export_data(id, format, comments, fields) {"),
    ("workflows/print_ui.rs", "let bytes = self.session.print_pdf(id, &settings).map_err(|e| e.to_string())?;"),
];

// Match distinctive engine methods regardless of how the Session or Document was obtained.
const DOCUMENT_METHODS: &[&str] = &[
    "accessibility_check", "combine", "combine_each", "combine_field_conflicts", "combine_grouped",
    "combine_grouped_reporting", "combine_ranges", "combine_unlocked", "combine_unlocked_reporting",
    "compare", "compare_pages", "compare_report", "compare_report_of", "compare_visual",
    "export_data", "extract", "optimized_bytes", "print_pdf", "print_pdf_marked",
    "sign_with_timestamp", "split_by_size", "timestamp_document",
];

fn tokens(source: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::new();
    let mut test_indent = None;
    let mut cfg_test = false;
    for (index, line) in source.lines().enumerate() {
        let code = line.trim_start();
        let indent = line.len() - code.len();
        // Inline test modules use matching indentation for the opening and closing lines.
        if let Some(module_indent) = test_indent {
            if indent == module_indent && code.trim_end() == "}" {
                test_indent = None;
            }
            continue;
        }
        if cfg_test && code.starts_with("mod ") && code.trim_end().ends_with('{') {
            test_indent = Some(indent);
        }
        cfg_test = code.trim_end() == "#[cfg(test)]" || code.starts_with("#[cfg(all(test,") || (cfg_test && code.starts_with("#["));
        if test_indent.is_some() || code.starts_with("//") {
            continue;
        }
        let mut start = 0;
        for (offset, ch) in code.match_indices(|ch: char| !ch.is_alphanumeric() && ch != '_') {
            if start < offset {
                tokens.push((index, &code[start..offset]));
            }
            start = offset + ch.len();
            if !ch.trim().is_empty() {
                tokens.push((index, ch));
            }
        }
        if start < code.len() {
            tokens.push((index, &code[start..]));
        }
    }
    tokens
}

fn blocking_calls(source: &str) -> Vec<usize> {
    let tokens = tokens(source);
    let mut hits = Vec::new();
    for (index, &(line, token)) in tokens.iter().enumerate() {
        let at = |offset: usize| tokens.get(offset).map(|&(_, word)| word);
        let method = at(index + 1) == Some("(") && index > 0 && at(index - 1) == Some(".");
        let on_session = index >= 2 && at(index - 2) == Some("session");
        let file_read = token == "read"
            && at(index + 1) == Some("(")
            && index >= 3
            && (at(index - 3), at(index - 2), at(index - 1)) == (Some("fs"), Some(":"), Some(":"));
        if file_read || (method && (DOCUMENT_METHODS.contains(&token) || (on_session && matches!(token, "sign" | "split")))) {
            hits.push(line);
        }
    }
    hits
}

fn scan(root: &Path, dir: &Path, allowed: &mut Vec<(&str, &str)>, violations: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("scan {}: {e}", dir.display())) {
        let entry = entry.expect("read UI source directory entry");
        let path = entry.path();
        if entry.file_type().expect("UI source entry type").is_dir() {
            scan(root, &path, allowed, violations);
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let relative = path.strip_prefix(root).expect("path under UI source").to_string_lossy().replace('\\', "/");
        let source = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let lines: Vec<_> = source.lines().collect();
        for line in blocking_calls(&source) {
            let code = lines[line].trim();
            if let Some(idx) = allowed.iter().position(|&(file, call)| file == relative && call == code) {
                allowed.swap_remove(idx);
            } else {
                violations.push(format!("{relative}:{}: {code}", line + 1));
            }
        }
    }
}

#[test]
fn ui_draw_modules_do_not_add_blocking_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    scan(&root, &root, &mut ALLOW.to_vec(), &mut violations);
    violations.sort();
    assert!(
        violations.is_empty(),
        "Move new blocking UI calls to a background job:\n{}",
        violations.join("\n")
    );
}

#[test]
fn blocking_call_patterns_handle_multiline_calls_and_keep_scanning_after_tests() {
    let source = concat!(
        "self.session.split_job(id, plan);\n",
        "std::fs::read_dir(path);\n",
        "// std::fs::read(path);\n",
        "#[cfg(all(test, not(target_arch = \"wasm32\")))]\n",
        "#[allow(clippy::unwrap_used)]\n",
        "mod tests {\n",
        "    fs::read(path);\n",
        "}\n",
        "self.session\n",
        "    .split\n",
        "    (id, plan);\n",
        "std::fs::\n",
        "    read(path);\n",
    );
    assert_eq!(blocking_calls(source), vec![9, 12]);
}
