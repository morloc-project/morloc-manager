//! Helpers shared by the unit tests and the binary tests in `tests/`.

use std::path::{Path, PathBuf};

pub fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under `src/`, sorted.
pub fn rust_sources() -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![manifest_dir().join("src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// The production code of every source file: files declared as
/// `#[cfg(test)] mod x;` are left out, and so is the body of every top-level
/// `#[cfg(test)] mod x { ... }`. Each entry keeps the original line numbers.
pub fn production_sources() -> Vec<(PathBuf, Vec<(usize, String)>)> {
    let files = rust_sources();
    let texts: Vec<(PathBuf, String)> =
        files.iter().map(|p| (p.clone(), std::fs::read_to_string(p).unwrap())).collect();
    let mut test_files: Vec<PathBuf> = Vec::new();
    for (path, text) in &texts {
        let dir = path.parent().unwrap();
        let stem = path.file_stem().unwrap().to_string_lossy();
        let child_dir = if stem == "main" || stem == "lib" || stem == "mod" {
            dir.to_path_buf()
        } else {
            dir.join(&*stem)
        };
        for name in cfg_test_file_modules(text) {
            test_files.push(child_dir.join(format!("{name}.rs")));
            test_files.push(child_dir.join(&name).join("mod.rs"));
        }
    }
    texts
        .into_iter()
        .filter(|(p, _)| !test_files.contains(p))
        .map(|(p, text)| {
            let lines = production_lines(&text);
            (p, lines)
        })
        .collect()
}

/// The path of `file` relative to `src/`, for messages.
pub fn src_relative(file: &Path) -> String {
    file.strip_prefix(manifest_dir().join("src")).unwrap_or(file).display().to_string()
}

fn module_decl(line: &str) -> Option<(&str, bool)> {
    let rest = line
        .strip_prefix("pub(crate) ")
        .or_else(|| line.strip_prefix("pub(super) "))
        .or_else(|| line.strip_prefix("pub "))
        .unwrap_or(line);
    let rest = rest.strip_prefix("mod ")?;
    if let Some(name) = rest.strip_suffix(';') {
        return Some((name.trim(), false));
    }
    let name = rest.strip_suffix('{')?;
    Some((name.trim(), true))
}

/// The line of the item that the attribute at `attr` applies to, past any
/// further attribute lines.
fn item_after_attributes(lines: &[&str], attr: usize) -> Option<usize> {
    (attr + 1..lines.len()).find(|&j| !lines[j].starts_with("#["))
}

fn cfg_test_file_modules(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if *line != "#[cfg(test)]" {
            continue;
        }
        if let Some((name, false)) = item_after_attributes(&lines, i).and_then(|j| module_decl(lines[j])) {
            out.push(name.to_string());
        }
    }
    out
}

fn production_lines(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i] == "#[cfg(test)]" {
            if let Some(j) = item_after_attributes(&lines, i) {
                if let Some((_, true)) = module_decl(lines[j]) {
                    i = j + 1;
                    while i < lines.len() && lines[i] != "}" {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
            }
        }
        out.push((i + 1, lines[i].to_string()));
        i += 1;
    }
    out
}

/// Compare `actual` with the golden file `testdata/<rel>`. With `MIM_BLESS`
/// on, write `actual` there instead.
pub fn golden(rel: &str, actual: &str) {
    let path = manifest_dir().join("testdata").join(rel);
    if morloc_deps::envvars::bool_var(morloc_deps::envvars::MIM_BLESS, false).unwrap_or_else(|e| panic!("{e}")) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!("golden {} unreadable ({e}); run the test with MIM_BLESS=1 to create it", path.display())
    });
    if expected == actual {
        return;
    }
    let exp: Vec<&str> = expected.lines().collect();
    let act: Vec<&str> = actual.lines().collect();
    let n = exp.iter().zip(&act).position(|(a, b)| a != b).unwrap_or(exp.len().min(act.len()));
    panic!(
        "{} differs at line {}:\n  expected: {:?}\n  actual:   {:?}\n(expected {} lines, got {}; \
         run with MIM_BLESS=1 to accept)",
        path.display(),
        n + 1,
        exp.get(n).copied().unwrap_or("<end>"),
        act.get(n).copied().unwrap_or("<end>"),
        exp.len(),
        act.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_lines_drop_test_modules_and_keep_line_numbers() {
        let text = "fn a() {}\n#[cfg(test)]\npub(crate) mod tests {\n    fn t() {}\n}\nfn b() {}\n";
        let kept: Vec<(usize, String)> = production_lines(text);
        assert_eq!(kept, vec![(1, "fn a() {}".to_string()), (6, "fn b() {}".to_string())]);
    }

    #[test]
    fn a_cfg_test_file_module_is_left_out() {
        let text = "#[cfg(test)]\nmod cli_tests;\nmod real;\n#[cfg(test)]\n#[allow(dead_code)]\nmod more;\n";
        assert_eq!(cfg_test_file_modules(text), vec!["cli_tests".to_string(), "more".to_string()]);
    }

    #[test]
    fn production_sources_leave_out_this_file() {
        let names: Vec<String> = production_sources().iter().map(|(p, _)| src_relative(p)).collect();
        assert!(!names.iter().any(|n| n == "testsupport.rs"), "{names:?}");
        assert!(names.iter().any(|n| n == "main.rs"), "{names:?}");
    }
}
