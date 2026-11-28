//! Tests of the crate's shape: which code may reach which.

use crate::testsupport::{manifest_dir, production_sources, rust_sources, src_relative};

/// The crate's modules: every file and directory under `src/`, and the
/// `morloc-deps` modules the root re-exports.
fn module_names() -> Vec<String> {
    let mut names: Vec<String> = rust_sources()
        .iter()
        .filter_map(|p| {
            let rel = src_relative(p);
            let first = rel.split('/').next()?.trim_end_matches(".rs").to_string();
            (first != "main").then_some(first)
        })
        .collect();
    let root = std::fs::read_to_string(manifest_dir().join("src/main.rs")).unwrap();
    let start = root.find("use morloc_deps::{").expect("main.rs re-exports morloc-deps modules") + "use morloc_deps::{".len();
    let end = start + root[start..].find('}').unwrap();
    names.extend(root[start..end].split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    names.sort();
    names.dedup();
    names
}

/// `text` with every comment and every string and character literal replaced
/// by spaces, newlines kept, so positions and line numbers still match.
fn code_only(text: &str) -> String {
    let b: Vec<char> = text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(b.len());
    let blank = |out: &mut Vec<char>, c: char| out.push(if c == '\n' { '\n' } else { ' ' });
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                blank(&mut out, b[i]);
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    blank(&mut out, b[i]);
                    blank(&mut out, b[i + 1]);
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    blank(&mut out, b[i]);
                    blank(&mut out, b[i + 1]);
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, b[i]);
                    i += 1;
                }
            }
        } else if c == 'r' && (next == Some('"') || next == Some('#')) && !b.get(i.wrapping_sub(1)).is_some_and(|p| p.is_alphanumeric() || *p == '_') {
            let mut j = i + 1;
            let mut hashes = 0;
            while b.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) != Some(&'"') {
                out.push(c);
                i += 1;
                continue;
            }
            let closing: Vec<char> = std::iter::once('"').chain(std::iter::repeat('#').take(hashes)).collect();
            j += 1;
            while j < b.len() && b[j..].iter().take(closing.len()).ne(closing.iter()) {
                j += 1;
            }
            let end = (j + closing.len()).min(b.len());
            for &ch in &b[i..end] {
                blank(&mut out, ch);
            }
            i = end;
        } else if c == '"' {
            blank(&mut out, c);
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    blank(&mut out, b[i]);
                    i += 1;
                }
                if i < b.len() {
                    blank(&mut out, b[i]);
                    i += 1;
                }
            }
            if i < b.len() {
                blank(&mut out, b[i]);
                i += 1;
            }
        } else if c == '\'' {
            let close = if next == Some('\\') {
                (i + 3..b.len().min(i + 12)).find(|&k| b[k] == '\'')
            } else if b.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            match close {
                Some(k) => {
                    for &ch in &b[i..=k] {
                        blank(&mut out, ch);
                    }
                    i = k + 1;
                }
                None => {
                    out.push(c);
                    i += 1;
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out.into_iter().collect()
}

fn ident_at(s: &str) -> &str {
    let n = s.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(s.len());
    &s[..n]
}

/// The first segment of every path in the use-group that starts at `s` (just
/// past its `{`), nested groups included.
fn group_heads(s: &str) -> Vec<String> {
    let mut heads = Vec::new();
    let mut depth = 0;
    let mut at_item = true;
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let c = bytes[i] as char;
        match c {
            '{' if at_item && depth == 0 => {
                heads.extend(group_heads(&s[i + 1..]));
                depth += 1;
                at_item = false;
            }
            '{' => depth += 1,
            '}' if depth == 0 => break,
            '}' => depth -= 1,
            ',' if depth == 0 => at_item = true,
            c if c.is_whitespace() => {}
            _ if at_item && depth == 0 => {
                heads.push(ident_at(&s[i..]).to_string());
                at_item = false;
            }
            _ => {}
        }
        i += 1;
    }
    heads
}

/// Every path in `code` that names something at the crate root, as the
/// root-level segment it names: `crate::x`, the heads of `crate::{..}`, and
/// `super::` chains that climb to the root from a module `depth` levels down
/// (inline `mod x {` blocks count as a level).
fn root_paths(code: &str, depth: usize) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let line_of = |pos: usize| code[..pos].matches('\n').count() + 1;
    let inline_depth = |pos: usize| {
        let mut opens: Vec<bool> = Vec::new();
        let mut i = 0;
        let bytes = code.as_bytes();
        while i < pos {
            match bytes[i] {
                b'{' => {
                    let before = code[..i].trim_end();
                    let is_mod = before.split_whitespace().rev().nth(1).is_some_and(|w| w == "mod");
                    opens.push(is_mod);
                }
                b'}' => {
                    opens.pop();
                }
                _ => {}
            }
            i += 1;
        }
        opens.iter().filter(|m| **m).count()
    };
    let is_path_start = |pos: usize| {
        let before = code[..pos].trim_end_matches("self::");
        !before.chars().next_back().is_some_and(|p| p.is_alphanumeric() || p == '_' || p == ':')
    };
    let mut from = 0;
    while let Some(off) = code[from..].find("crate::") {
        let pos = from + off;
        from = pos + "crate::".len();
        if !is_path_start(pos) {
            continue;
        }
        let rest = &code[from..];
        if let Some(group) = rest.strip_prefix('{') {
            for h in group_heads(group) {
                found.push((line_of(pos), h));
            }
        } else {
            found.push((line_of(pos), ident_at(rest).to_string()));
        }
    }
    let mut from = 0;
    while let Some(off) = code[from..].find("super::") {
        let pos = from + off;
        if !is_path_start(pos) {
            from = pos + "super::".len();
            continue;
        }
        let mut k = 0;
        let mut end = pos;
        while code[end..].starts_with("super::") {
            k += 1;
            end += "super::".len();
        }
        from = end;
        if k >= depth + inline_depth(pos) {
            let rest = &code[end..];
            if let Some(group) = rest.strip_prefix('{') {
                for h in group_heads(group) {
                    found.push((line_of(pos), h));
                }
            } else {
                found.push((line_of(pos), ident_at(rest).to_string()));
            }
        }
    }
    found
}

/// How many levels below the crate root the module of `rel` (a path under
/// `src/`) sits.
fn module_depth(rel: &str) -> usize {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.last() == Some(&"mod.rs") {
        parts.len() - 1
    } else {
        parts.len()
    }
}

/// Code below the crate root names what it uses by its module, never through
/// the root, and only the command line names the command line: the logic
/// beneath it must not depend on how it is invoked.
#[test]
fn no_module_reaches_into_the_crate_root() {
    let modules = module_names();
    let mut offenders = Vec::new();
    for (path, lines) in production_sources() {
        let rel = src_relative(&path);
        if rel == "main.rs" {
            continue;
        }
        let mut text = String::new();
        let mut numbers = Vec::new();
        for (n, line) in &lines {
            text.push_str(line);
            text.push('\n');
            numbers.push(*n);
        }
        let in_cli = rel.starts_with("cli/");
        for (line, head) in root_paths(&code_only(&text), module_depth(&rel)) {
            let reachable = head == "self" || (modules.contains(&head) && (head != "cli" || in_cli));
            if !reachable {
                offenders.push(format!("{rel}:{}: {head}", numbers[line - 1]));
            }
        }
    }
    assert!(offenders.is_empty(), "{offenders:#?}");
}

#[test]
fn every_root_path_form_is_seen() {
    let code = code_only(
        "use crate::{config, types::{Scope, Version}, base_mounts};\n\
         let s = \"https://x\"; crate::bad_one();\n\
         // crate::in_a_comment()\n\
         let r = r#\"crate::in_a_raw_string\"#;\n\
         super::from_the_root();\n\
         mod inner { fn f() { super::in_the_file(); super::super::root_again(); } }\n\
         let c = ('\\'','\"'); crate::after_a_quote_char();\n\
         self::super::via_self();\n\
         mod  spaced { fn g() { super::in_the_file_too(); } }\n\
         let l: &'static str = \"\"; foo_crate::not_a_path();\n",
    );
    let heads: Vec<String> = root_paths(&code, 1).into_iter().map(|(_, h)| h).collect();
    assert_eq!(heads, ["config", "types", "base_mounts", "bad_one", "after_a_quote_char", "from_the_root", "root_again", "via_self"]);
    assert_eq!(module_depth("serve/mod.rs"), 1);
    assert_eq!(module_depth("serve/leader.rs"), 2);
    assert_eq!(module_depth("paths.rs"), 1);
}

/// Sites that write to the terminal (macros or the standard stream handles) or
/// end the process, per file outside the command line. The command line decides
/// what the user sees and how the process ends; these are what is left to lift
/// out of the logic beneath it.
/// A count may only fall: lower it here when it does.
const OUTPUT_SITES: &[(&str, usize)] = &[
    ("bridge.rs", 2),
    ("cert.rs", 8),
    ("clean.rs", 5),
    ("config.rs", 1),
    ("container.rs", 8),
    ("creating.rs", 7),
    ("demos.rs", 5),
    ("doctor.rs", 29),
    ("dotfiles.rs", 2),
    ("envagent.rs", 10),
    ("environment.rs", 5),
    ("envlock.rs", 1),
    ("fhs.rs", 1),
    ("freeze.rs", 15),
    ("inputs.rs", 2),
    ("localdeps.rs", 1),
    ("materialize/image.rs", 12),
    ("materialize/mod.rs", 6),
    ("materialize/native.rs", 3),
    ("materialize/store.rs", 2),
    ("paths.rs", 2),
    ("provision.rs", 3),
    ("requirements.rs", 3),
    ("runner/capture.rs", 1),
    ("runner/in_container.rs", 17),
    ("runner/native.rs", 12),
    ("runtime_source.rs", 1),
    ("serve/eval.rs", 1),
    ("serve/mod.rs", 24),
    ("serve/state.rs", 4),
];

fn output_sites(code: &str) -> usize {
    let mut n = 0;
    for pat in ["print!", "println!", "eprint!", "eprintln!", "dbg!", "stdout()", "stderr()", "process::exit(", "process::abort("] {
        let mut from = 0;
        while let Some(off) = code[from..].find(pat) {
            let pos = from + off;
            let before = code[..pos].chars().next_back();
            if !before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                n += 1;
            }
            from = pos + pat.len();
        }
    }
    n
}

#[test]
fn output_stays_with_the_command_line() {
    let mut actual: Vec<(String, usize)> = Vec::new();
    for (path, lines) in production_sources() {
        let rel = src_relative(&path);
        if rel.starts_with("cli/") || rel == "main.rs" {
            continue;
        }
        let text: String = lines.iter().map(|(_, l)| format!("{l}\n")).collect();
        let n = output_sites(&code_only(&text));
        if n > 0 {
            actual.push((rel, n));
        }
    }
    let mut problems = Vec::new();
    for (file, n) in &actual {
        let allowed = OUTPUT_SITES.iter().find(|(f, _)| f == file).map_or(0, |(_, a)| *a);
        if *n > allowed {
            problems.push(format!("{file}: {n} output sites, {allowed} allowed; return the text to the command line instead"));
        } else if *n < allowed {
            problems.push(format!("{file}: {n} output sites; lower its allowance from {allowed}"));
        }
    }
    for (file, allowed) in OUTPUT_SITES {
        if !actual.iter().any(|(f, _)| f == file) {
            problems.push(format!("{file}: no output sites; remove its allowance of {allowed}"));
        }
    }
    assert!(problems.is_empty(), "{}\nactual:\n{}", problems.join("\n"),
        actual.iter().map(|(f, n)| format!("    (\"{f}\", {n}),")).collect::<Vec<_>>().join("\n"));
}

#[test]
fn output_sites_are_counted_in_code_only() {
    let code = code_only("println!(\"a\"); // eprintln!(\"b\")\nlet s = \"print!\"; my_print!(x); std::process::exit(1);\nwriteln!(io::stderr(), \"c\");\n");
    assert_eq!(output_sites(&code), 3);
}

/// Whether a quoted run in `line` has a word, six or more spaces, then
/// another word: the trace of a `\` line continuation lost when a message
/// was rewrapped, which leaves the next line's indentation mid-sentence.
fn has_lost_continuation(line: &str) -> bool {
    let mut quoted: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, cur.as_mut()) {
            ('\\', Some(q)) => {
                q.push(c);
                if let Some(n) = chars.next() {
                    q.push(n);
                }
            }
            ('"', Some(_)) => quoted.extend(cur.take()),
            ('"', None) => cur = Some(String::new()),
            (_, Some(q)) => q.push(c),
            (_, None) => {}
        }
    }
    for segment in &quoted {
        let b = segment.as_bytes();
        let mut k = 0;
        while k < b.len() {
            if b[k] == b' ' {
                let start = k;
                while k < b.len() && b[k] == b' ' {
                    k += 1;
                }
                let before = start.checked_sub(1).map(|j| b[j]);
                let after = b.get(k).copied();
                let wordish = |c: Option<u8>| {
                    c.is_some_and(|c| c.is_ascii_lowercase() || matches!(c, b',' | b'.' | b'(' | b')' | b'\''))
                };
                if k - start >= 6 && wordish(before) && wordish(after) {
                    return true;
                }
            } else {
                k += 1;
            }
        }
    }
    false
}

#[test]
fn no_message_has_a_lost_line_continuation() {
    let mut offenders = Vec::new();
    for (path, lines) in production_sources() {
        for (n, line) in lines {
            if has_lost_continuation(&line) {
                offenders.push(format!("{}:{n}: {}", src_relative(&path), line.trim()));
            }
        }
    }
    assert!(offenders.is_empty(), "{offenders:#?}");
}

#[test]
fn a_lost_continuation_is_told_from_alignment() {
    assert!(has_lost_continuation(r#"format!("cannot be removed. While              it is there")"#));
    assert!(!has_lost_continuation(r#"println!("  Runtime:      {}", x)"#));
    assert!(!has_lost_continuation(r#"println!("Mode:      dev (compiler built from source)")"#));
    assert!(has_lost_continuation(r#"format!("left at '{}'              cannot be removed")"#));
    assert!(!has_lost_continuation(r#"println!("    {label:<6}      {}", flags)"#));
    assert!(has_lost_continuation(r#"format!("a \"quoted\" word      and the rest")"#));
}

/// RUN-1: every process mim launches into an environment's container is
/// built by `runner::launch`, so what such a process gets is decided in one
/// place. The others build a container that is not a process in an
/// environment, and each is named here with what it is. This counts
/// constructions in the source text: a launch built by cloning another and
/// changing it is not seen.
const CONTAINER_BUILDERS: &[(&str, usize, &str)] = &[
    ("runner/launch.rs", 1, "every process in an environment"),
    ("container.rs", 2, "copying a volume; handing files back to the caller"),
    ("environment.rs", 1, "asking an image for its morloc version"),
    ("requirements.rs", 1, "probing a base image before it is built on"),
    ("freeze.rs", 1, "the linkage check of a frozen image, which stands alone"),
    ("doctor.rs", 1, "the ldd probe of the toolchain prefix alone"),
    ("serve/mod.rs", 1, "validating a frozen image, which stands alone"),
];

#[test]
fn every_environment_container_is_built_by_launch() {
    let mut actual: Vec<(String, usize)> = Vec::new();
    for (path, lines) in production_sources() {
        let text: String = lines.iter().map(|(_, l)| format!("{l}\n")).collect();
        let code = code_only(&text);
        let full_literals = code.matches("RunConfig {").count() - code.matches("struct RunConfig {").count()
            - code.matches("impl RunConfig {").count();
        let n = code.matches("RunConfig::new(").count().max(full_literals);
        if n > 0 {
            actual.push((src_relative(&path), n));
        }
    }
    let mut problems = Vec::new();
    for (file, n) in &actual {
        match CONTAINER_BUILDERS.iter().find(|(f, _, _)| f == file) {
            Some((_, allowed, _)) if allowed == n => {}
            Some((_, allowed, _)) => problems.push(format!("{file}: {n} containers built, {allowed} listed")),
            None => problems.push(format!("{file}: builds {n} container(s); a process in an environment is built by runner::launch")),
        }
    }
    for (file, _, _) in CONTAINER_BUILDERS {
        if !actual.iter().any(|(f, _)| f == file) {
            problems.push(format!("{file}: builds no container; remove it from the list"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
