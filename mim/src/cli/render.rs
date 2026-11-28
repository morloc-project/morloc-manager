//! Rendering results for the terminal.

use crate::config as cfg;
use crate::environment::installed_program_names;
use crate::types::{*};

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
        let installed = installed_program_names(&cfg::env_data_dir(
            cfg::find_env_scope(env).unwrap_or(Scope::Local),
            env,
        ));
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
