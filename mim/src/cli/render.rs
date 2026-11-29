//! Rendering results for the terminal.

use crate::config as cfg;
use crate::environment::installed_program_names;
use crate::types::{*};
use crate::environment;
use crate::creating;
use crate::cli::info::env_version_marker;

/// Post-rebuild banner, shared by `update` and `modify` so the two never drift.
/// Takes only the backend flag (not the whole config) so it cannot grow a read
/// of a possibly-stale post-rebuild field.
pub(crate) fn report_rematerialized(is_native: bool, env_name: &str) {
    if is_native {
        eprintln!("Native environment '{env_name}' re-materialized.");
    } else {
        anstream::eprintln!("\x1b[1;32mContainer environment '{env_name}' rebuilt.\x1b[0m");
    }
}

/// Report what a build newly installed, and the one command that makes it
/// reachable.
///
/// A program is named after its `module` declaration, not the file it was built
/// from, so the name to expose is not the name the user just typed. Saying it
/// here removes the step where they have to go and look. Silent when a build
/// only rebuilt what was already installed, which is most of them.
pub(crate) fn report_newly_installed(
    before: &std::collections::BTreeSet<String>,
    after: &std::collections::BTreeSet<String>,
) {
    let new: Vec<&String> = after.difference(before).collect();
    if new.is_empty() {
        return;
    }
    let names: Vec<&str> = new.iter().map(|n| n.as_str()).collect();
    eprintln!("Installed: {}", names.join(", "));
    eprintln!("Add to a view to serve:");
    for n in &names {
        eprintln!("  mim view add {n} --as mcp,api");
    }
}

/// Print an environment's exposure set (modules with their protocols, and the
/// eval capability). Under --json, pure JSON on stdout.
pub(crate) fn print_views(env: &str, views: &ViewSet, json: bool) {
    if json {
        let v = serde_json::json!({
            "environment": env,
            "mcp": views.mcp,
            "api": views.api,
            "eval": views.eval.as_ref().map(|e| serde_json::json!({ "allow": e.allow })),
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    if views.is_empty() {
        // Name what could go in one: a program is named after its module
        // declaration rather than its source file, so the reader may not know
        // what to type.
        println!("'{env}' presents no views.");
        let installed = cfg::env_data_dir(cfg::find_env_scope(env).unwrap_or(Scope::Local), env)
            .map(|d| installed_program_names(&d))
            .unwrap_or_default();
        if installed.is_empty() {
            println!("  Nothing is installed yet: mim install <src>.loc");
        } else {
            println!("  Add one with:");
            for p in installed {
                println!("    mim view add {p} --as mcp,api");
            }
        }
        return;
    }
    println!("Views of '{env}':");
    for m in views.viewed_modules() {
        let protos: Vec<&str> = views.protocols_of(&m).iter().map(|p| p.as_str()).collect();
        println!("  {m}  [{}]", protos.join(", "));
    }
    match &views.eval {
        Some(e) if e.allow.is_empty() => println!("  eval  [enabled; empty allow-list]"),
        Some(e) => println!("  eval  [enabled; allow: {}]", e.allow.join(", ")),
        None => {}
    }
    println!("\nRun 'mim start' to serve these views.");
}

/// Print a client `mcpServers` config entry (HTTP transport) as PURE JSON on
/// stdout -- so `> file` / `| jq` capture clean config. A token, if present,
/// adds the `Authorization` header. Any human-facing text is the caller's
/// responsibility (stderr).
pub(crate) fn print_http_mcp_config(name: &str, url_host: &str, port: u16, token: Option<&str>) {
    let config = build_http_mcp_config(name, url_host, port, token);
    println!("{}", serde_json::to_string_pretty(&config).unwrap_or_default());
}

fn build_http_mcp_config(
    name: &str,
    url_host: &str,
    port: u16,
    token: Option<&str>,
) -> serde_json::Value {
    let mut entry = serde_json::json!({ "url": format!("http://{url_host}:{port}/mcp") });
    if let Some(t) = token {
        entry["headers"] = serde_json::json!({ "Authorization": format!("Bearer {t}") });
    }
    let mut servers = serde_json::Map::new();
    servers.insert(name.to_string(), entry);
    serde_json::json!({ "mcpServers": serde_json::Value::Object(servers) })
}

/// `mim ls --json`.
pub(crate) fn ls_json(r: &environment::ListReport) -> String {
    #[derive(serde::Serialize)]
    struct LsOutput<'a> {
        local: &'a [environment::EnvInfo],
        system: &'a [environment::EnvInfo],
        #[serde(skip_serializing_if = "Vec::is_empty")]
        local_incomplete: Vec<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        system_incomplete: Vec<String>,
    }
    let names = |v: &[(String, creating::Remnant)]| -> Vec<String> { v.iter().map(|(n, _)| n.clone()).collect() };
    let output = LsOutput {
        local: &r.local,
        system: &r.system,
        local_incomplete: names(&r.local_remnants),
        system_incomplete: names(&r.system_remnants),
    };
    format!("{}\n", serde_json::to_string_pretty(&output).unwrap())
}

/// `mim ls`.
pub(crate) fn ls_text(r: &environment::ListReport) -> String {
    let described = |v: &[(String, creating::Remnant)]| -> Vec<String> {
        v.iter()
            .map(|(n, r)| match r {
                creating::Remnant::Busy => format!("{n} (being created)"),
                creating::Remnant::Unreadable => format!("{n} (left by a `mim new`; cannot inspect)"),
                _ => format!("{n} (incomplete; `mim rm {n}` removes it)"),
            })
            .collect()
    };
    let (local_remnants, system_remnants) = (described(&r.local_remnants), described(&r.system_remnants));
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    for (heading, envs, first) in [("Local environments:", &r.local, true), ("System environments:", &r.system, false)] {
        if envs.is_empty() {
            continue;
        }
        if !first && !r.local.is_empty() {
            line(String::new());
        }
        line(heading.to_string());
        for e in envs {
            let default_mark = if e.is_default { " (default)" } else { "" };
            line(format!("  {}{}{}", e.name, env_version_marker(e), default_mark));
        }
    }
    for (label, list) in [("Local", &local_remnants), ("System", &system_remnants)] {
        if !list.is_empty() {
            line(String::new());
            line(format!("{label} remnants of a failed `mim new`:"));
            for r in list {
                line(format!("  {r}"));
            }
        }
    }
    if r.local.len() + r.system.len() == 0 && local_remnants.is_empty() && system_remnants.is_empty() {
        line("No environments found. Create one with: mim new".to_string());
    }
    out
}

/// `mim status --json`.
pub(crate) fn status_json(servers: &[crate::serve::ServeContainerInfo]) -> String {
    #[derive(serde::Serialize)]
    struct StatusOutput<'a> {
        containers: &'a [crate::serve::ServeContainerInfo],
    }
    format!("{}\n", serde_json::to_string_pretty(&StatusOutput { containers: servers }).unwrap())
}

/// `mim status`. `sudo_hint` says where a serve this user cannot see may be.
pub(crate) fn status_text(servers: &[crate::serve::ServeContainerInfo], sudo_hint: &str) -> String {
    if servers.is_empty() {
        return format!("No servers running{sudo_hint}.\n");
    }
    let mut out = String::from("Servers:\n");
    out.push_str(&format!("  {:<16} {:<12} {:<20} {:<32} STATUS\n", "ENV", "MODE", "MODULES", "URL"));
    for c in servers {
        out.push_str(&format!("  {:<16} {:<12} {:<20} {:<32} {}\n", c.env, c.mode, c.modules, c.url, c.status));
    }
    out
}

/// One `doctor` finding as text, as it is made. `first` is whether no
/// section has been shown yet. It carries ANSI colours; print it through
/// `anstream`, which strips them off a terminal.
pub(crate) fn doctor_event_text(e: &crate::doctor::Event, first: &mut bool) -> String {
    use crate::doctor::Event;
    match e {
        Event::Section(title) => {
            let lead = if *first { "" } else { "\n" };
            *first = false;
            format!("{lead}{title}\n")
        }
        Event::Check(c) => {
            let msg = &c.message;
            match c.result.as_str() {
                "ok" => format!("  \x1b[1;32m[ok]\x1b[0m {msg}\n"),
                "warning" => format!("  \x1b[1;33m[!!]\x1b[0m {msg}\n"),
                "error" => format!("  \x1b[1;31m[EE]\x1b[0m {msg}\n"),
                // Skips are low-signal; dim the whole line.
                _ => format!("  \x1b[2m[--] {msg}\x1b[0m\n"),
            }
        }
        Event::Note(text) => format!("{text}\n"),
    }
}

/// The `doctor` header: the environment and what it runs on.
pub(crate) fn doctor_header(env: &str, scope: &str, engine: Option<&str>) -> String {
    let runs_on = match engine {
        Some(e) => format!("Engine:      {e}"),
        None => "Backend:     native".to_string(),
    };
    format!("Environment: {env} ({scope})\n{runs_on}\n\n")
}

/// The closing `N passed, M warnings, K errors` line, the counts of
/// warnings and errors coloured only when there are some.
pub(crate) fn doctor_summary_text(s: &crate::doctor::DoctorSummary) -> String {
    let count = |n: u32, label: &str, ansi: &str| {
        if n > 0 { format!("\x1b[{ansi}m{n} {label}\x1b[0m") } else { format!("{n} {label}") }
    };
    format!(
        "\n\x1b[1;32m{} passed\x1b[0m, {}, {}\n",
        s.ok,
        count(s.warnings, "warnings", "1;33"),
        count(s.errors, "errors", "1;31")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, version: Option<Version>, is_default: bool, is_dev: bool) -> environment::EnvInfo {
        environment::EnvInfo { name: name.to_string(), morloc_version: version, is_default, is_dev, arch: None }
    }

    /// `mim ls`, as text and as JSON, for environments of every kind, the
    /// remnants of every kind of failed `new`, and an empty listing.
    #[test]
    fn ls_output_is_unchanged() {
        let full = environment::ListReport {
            local: vec![info("a", Some(Version::new(0, 98, 1)), true, false), info("d", Some(Version::new(0, 96, 0)), false, true)],
            system: vec![info("s", None, false, false)],
            local_remnants: vec![
                ("b".to_string(), creating::Remnant::Incomplete),
                ("c".to_string(), creating::Remnant::Busy),
                ("e".to_string(), creating::Remnant::Unreadable),
            ],
            system_remnants: vec![("t".to_string(), creating::Remnant::Unmarked)],
        };
        let system_only = environment::ListReport {
            local: Vec::new(),
            system: vec![info("s", Some(Version::new(1, 0, 0)), true, false)],
            local_remnants: Vec::new(),
            system_remnants: Vec::new(),
        };
        let empty = environment::ListReport {
            local: Vec::new(),
            system: Vec::new(),
            local_remnants: Vec::new(),
            system_remnants: Vec::new(),
        };
        let mut out = String::new();
        for (title, r) in [("full", &full), ("system only", &system_only), ("empty", &empty)] {
            out.push_str(&format!("== {title}: text\n{}== {title}: json\n{}\n", ls_text(r), ls_json(r)));
        }
        crate::testsupport::golden("output/ls.txt", &out);
    }

    fn server(env: &str, status: &str) -> crate::serve::ServeContainerInfo {
        crate::serve::ServeContainerInfo {
            name: format!("morloc-serve-u-{env}"),
            env: env.to_string(),
            ports: "8080".to_string(),
            status: status.to_string(),
            mode: "mcp+api".to_string(),
            modules: "dna, rna".to_string(),
            url: "http://127.0.0.1:8080 (token)".to_string(),
        }
    }

    /// `mim status`, as text and as JSON, with servers and with none.
    #[test]
    fn status_output_is_unchanged() {
        let servers = vec![server("e", "running (podman)"), server("n", "unknown (native, pid 7)")];
        let mut out = String::new();
        for (title, list) in [("servers", &servers[..]), ("none", &[][..])] {
            out.push_str(&format!("== {title}: text\n{}== {title}: json\n{}\n", status_text(list, ". A serve started with sudo is visible only to sudo"), status_json(list)));
        }
        crate::testsupport::golden("output/status.txt", &out);
    }

    /// The empty listing is one sentence, with or without the sudo hint.
    #[test]
    fn no_servers_is_one_sentence() {
        assert_eq!(status_text(&[], ""), "No servers running.\n");
        assert_eq!(
            status_text(&[], ". A serve started with sudo is visible only to sudo"),
            "No servers running. A serve started with sudo is visible only to sudo.\n"
        );
    }

    #[test]
    fn http_mcp_config_loopback_has_no_headers() {
        let v = build_http_mcp_config("dna", "127.0.0.1", 9000, None);
        let e = &v["mcpServers"]["dna"];
        assert_eq!(e["url"], "http://127.0.0.1:9000/mcp");
        assert!(e.get("headers").is_none(), "loopback config must carry no token");
    }

    #[test]
    fn http_mcp_config_offbox_carries_bearer_header() {
        let v = build_http_mcp_config("dna", "host.example", 9000, Some("s3cret"));
        let e = &v["mcpServers"]["dna"];
        assert_eq!(e["url"], "http://host.example:9000/mcp");
        assert_eq!(e["headers"]["Authorization"], "Bearer s3cret");
    }

    /// `doctor` as text: sections apart, progress as a plain line.
    #[test]
    fn doctor_findings_read_as_text() {
        use crate::doctor::{CheckResult, DoctorSummary, Event};
        let mut first = true;
        let check = CheckResult { category: "c".into(), result: "warning".into(), message: "m".into() };
        let text: String = [
            Event::Section("A"),
            Event::Check(&check),
            Event::Note("Running smoke tests for 2 programs...".into()),
            Event::Section("B"),
        ]
        .iter()
        .map(|e| doctor_event_text(e, &mut first))
        .collect();
        assert_eq!(text, "A\n  \x1b[1;33m[!!]\x1b[0m m\nRunning smoke tests for 2 programs...\n\nB\n");
        let summary = doctor_summary_text(&DoctorSummary { ok: 3, warnings: 0, errors: 1 });
        assert_eq!(summary, "\n\x1b[1;32m3 passed\x1b[0m, 0 warnings, \x1b[1;31m1 errors\x1b[0m\n");
    }
}
