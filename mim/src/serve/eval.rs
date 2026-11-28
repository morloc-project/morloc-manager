//! The client side of `mim eval`: one expression sent to a running server.

use crate::error::{ManagerError, Result};
use crate::types::*;

/// The HTTP request `mim eval` sends. Kept separate from the socket work so the
/// wire shape is testable: an `Authorization` header appears exactly when a
/// token was resolved, and the body is the expression as JSON.
fn eval_request(expr: &str, token: Option<&str>) -> String {
    let body = format!(
        "{{\"expr\":{}}}",
        serde_json::to_string(expr).unwrap_or_default()
    );
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    format!(
        "POST /eval HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         {auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The port to reach a serve on: the one asked for, else the one the serve
/// reported when it started.
///
/// A serve picks its own port, so a fixed default would connect to whatever else
/// happens to be listening -- or to nothing, and then report that no serve is
/// running while one is.
fn resolve_eval_port(env_name: &str, port: Option<u16>, rt: Option<&ServeRuntime>) -> Result<u16> {
    port.or_else(|| rt.map(|r| r.port)).ok_or_else(|| {
        ManagerError::EnvError(format!(
            "the serve for '{env_name}' did not record a port. Name one with --port."
        ))
    })
}

/// Refuse to evaluate against the env's own server when it was started
/// without eval, naming the fix, instead of sending a request it will reject.
/// An explicit `--port` may name another server, so it is not checked.
fn require_eval_served(env_name: &str, port: Option<u16>, rt: Option<&ServeRuntime>) -> Result<()> {
    match (port, rt) {
        (None, Some(r)) if !r.eval => Err(ManagerError::EnvError(format!(
            "the server for '{env_name}' was started without eval. Enable it with \
             `mim view eval --env {env_name} --allow <module>...`, then restart with \
             `mim start --env {env_name} --force`."
        ))),
        _ => Ok(()),
    }
}

/// Evaluate an expression against a running serve.
///
/// The port and the token come from the serve itself wherever possible. A serve
/// picks its own port, so a fixed default would connect to whatever else happens
/// to be listening -- or to nothing, and report that no serve is running while
/// one is. The token is not recorded (a secret does not belong in a state file),
/// but whether one is required is, which is enough to say so before the request
/// comes back as an opaque 401.
pub(crate) fn eval_against_serve(
    env_name: &str,
    expr: &str,
    port: Option<u16>,
    auth_token: Option<String>,
    rt: Option<&ServeRuntime>,
) -> Result<()> {
    use std::io::{Read as IoRead, Write as IoWrite};

    require_eval_served(env_name, port, rt)?;
    let port = resolve_eval_port(env_name, port, rt)?;
    let token = auth_token
        .or_else(|| std::env::var(crate::envvars::MCP_TOKEN).ok().filter(|s| !s.is_empty()));
    if token.is_none() && rt.map(|r| r.token_required).unwrap_or(false) {
        return Err(ManagerError::EnvError(format!(
            "the serve for '{env_name}' requires a bearer token. Supply it with \
             --auth-token, or set MORLOC_MCP_TOKEN."
        )));
    }

    let addr = format!("127.0.0.1:{port}");
    let mut stream = std::net::TcpStream::connect(&addr).map_err(|e| {
        ManagerError::EnvError(format!(
            "cannot reach the serve for '{env_name}' on {addr}: {e}\n  \
             Check `mim status`, or start one with `mim start --env {env_name}`."
        ))
    })?;
    stream
        .write_all(eval_request(expr, token.as_deref()).as_bytes())
        .map_err(|e| ManagerError::EnvError(format!("failed to send the request: {e}")))?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| ManagerError::EnvError(format!("failed to read the response: {e}")))?;

    println!("{}", interpret_eval_response(env_name, &response)?);
    Ok(())
}

/// The body of a successful eval response, or the failure it reports. The
/// router answers a failed evaluation with a 5xx and a refused one with a 4xx,
/// each carrying `{"error": ...}`; only a 2xx is a result.
fn interpret_eval_response(env_name: &str, response: &str) -> Result<String> {
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((response, ""));
    let code: Option<u16> = head
        .lines()
        .next()
        .filter(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok());
    match code {
        Some(200..=299) => Ok(body.to_string()),
        Some(401) => Err(ManagerError::EnvError(format!(
            "the serve for '{env_name}' rejected the token. Supply the one `mim start` \
             printed with --auth-token, or set MORLOC_MCP_TOKEN."
        ))),
        Some(code) => {
            let reason = serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or_else(|| body.trim().to_string());
            Err(ManagerError::EnvError(format!("eval failed (HTTP {code}): {reason}")))
        }
        None => Err(ManagerError::EnvError(format!(
            "the serve for '{env_name}' sent a response that is not HTTP:\n{response}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_carries_a_token_only_when_it_has_one() {
        let bare = eval_request("add 1 2", None);
        assert!(!bare.contains("Authorization"), "{bare}");
        assert!(bare.contains(r#"{"expr":"add 1 2"}"#), "{bare}");

        let authed = eval_request("add 1 2", Some("s3cret"));
        assert!(authed.contains("Authorization: Bearer s3cret"), "{authed}");
        // The body is unchanged by the header, and the length still describes it.
        assert!(authed.contains(r#"{"expr":"add 1 2"}"#), "{authed}");
        assert!(authed.contains("Content-Length: 18"), "{authed}");
    }

    #[test]
    fn eval_says_a_token_is_needed_before_asking_for_a_401() {
        // The serve records THAT a token is required, never the token itself.
        let rt = serve_record(9090, true);
        let err = eval_against_serve("dev", "add 1 2", None, None, Some(&rt))
            .unwrap_err()
            .to_string();
        assert!(err.contains("requires a bearer token"), "{err}");
        assert!(err.contains(crate::envvars::MCP_TOKEN), "{err}");
    }

    #[test]
    fn eval_reaches_for_the_port_the_serve_reported() {
        // A serve picks its own port. Defaulting to a fixed one connects to
        // whatever else is listening, or to nothing, and then reports that no
        // serve is running while one is.
        let rt = serve_record(9090, false);
        assert_eq!(resolve_eval_port("dev", None, Some(&rt)).unwrap(), 9090);
        // An explicit port still wins.
        assert_eq!(resolve_eval_port("dev", Some(7000), Some(&rt)).unwrap(), 7000);
        // With neither, say so rather than guessing.
        let err = resolve_eval_port("dev", None, None).unwrap_err().to_string();
        assert!(err.contains("--port"), "{err}");
    }

    /// Only a 2xx eval response is a result; a failed or refused evaluation
    /// exits nonzero with the router's reason.
    #[test]
    fn an_eval_error_status_is_an_error() {
        let ok = interpret_eval_response("e", "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\",\"result\":2}");
        assert_eq!(ok.unwrap(), "{\"status\":\"ok\",\"result\":2}");
        let failed = interpret_eval_response("e", "HTTP/1.1 500 Internal Server Error\r\n\r\n{\"status\":\"error\",\"error\":\"type mismatch\"}");
        let err = failed.unwrap_err().to_string();
        assert!(err.contains("HTTP 500") && err.contains("type mismatch"), "{err}");
        for code in ["400 Bad Request", "403 Forbidden", "404 Not Found"] {
            let r = format!("HTTP/1.1 {code}\r\n\r\n{{\"error\":\"x\"}}");
            assert!(interpret_eval_response("e", &r).is_err(), "{code}");
        }
        let token = interpret_eval_response("e", "HTTP/1.0 401 Unauthorized\r\n\r\n").unwrap_err();
        assert!(token.to_string().contains("rejected the token"), "{token}");
        assert!(interpret_eval_response("e", "garbage").is_err());
    }

    /// `mim eval` refuses up front when the env's server has eval off.
    #[test]
    fn eval_against_a_server_without_eval_is_refused() {
        let rt = |eval: bool| ServeRuntime {
            mcp: Vec::new(),
            api: vec!["m".to_string()],
            eval,
            host: "127.0.0.1".to_string(),
            port: 9000,
            token_required: false,
            handle: ServeHandle::Native { pid: 1, pgid: 1, start: None, boot: None },
        };
        let err = require_eval_served("e", None, Some(&rt(false))).unwrap_err().to_string();
        assert!(err.contains("without eval"), "{err}");
        assert!(require_eval_served("e", None, Some(&rt(true))).is_ok());
        assert!(require_eval_served("e", Some(9001), Some(&rt(false))).is_ok());
        assert!(require_eval_served("e", None, None).is_ok());
    }

    fn serve_record(port: u16, token_required: bool) -> ServeRuntime {
        ServeRuntime {
            mcp: vec!["dna".to_string()],
            api: Vec::new(),
            eval: true,
            host: "127.0.0.1".to_string(),
            port,
            token_required,
            handle: ServeHandle::Native { pid: 1, pgid: 1, start: None, boot: None },
        }
    }
}
