//! The `fabro api` namespace (work#1947): the authenticated read-only
//! passthrough for live proofs. GET only in v1 — writes stay
//! engine-mediated (ADR-0019) — and no verb-specific projections: the
//! verb prints the server's raw response body, so a deployed behavior
//! is provable with one call instead of curl plus auth.json
//! archaeology.

use anyhow::{Context as _, Result, anyhow, bail};
use fabro_util::exit::{ErrorExt, ExitClass};

use crate::args::{ApiCommand, ApiGetArgs, ApiNamespace};
use crate::command_context::CommandContext;

pub(crate) async fn dispatch(ns: ApiNamespace, base_ctx: &CommandContext) -> Result<()> {
    match ns.command {
        ApiCommand::Get(args) => Box::pin(get(args, base_ctx)).await,
    }
}

/// GET one API path and print the raw response body. The server and
/// token resolve exactly like every verb — the same `--server` seating,
/// the same OAuth refresh-and-retry on a stale token — the `/api/v1`
/// base is prefixed here, and the body comes out verbatim, success or
/// failure.
async fn get(args: ApiGetArgs, base_ctx: &CommandContext) -> Result<()> {
    // The path is validated before any connection is made, so a bad
    // argument fails fast with its own message.
    let path = api_path(&args.path)?;
    let ctx = base_ctx.with_target(&args.server)?;
    let printer = ctx.printer();
    let client = ctx.server().await?;
    let url = format!("{}/api/v1{path}", client.base_url());
    let response = client
        .send_http_response(|http| async move { http.get(&url).send().await })
        .await?;
    match response {
        Ok(response) => {
            let body = response.text().await.context("reading the response body")?;
            fabro_util::printout!(printer, "{body}");
            Ok(())
        }
        Err(api_error) => {
            // The error body is still the proof: print it raw, then
            // fail with the status. A 401 after the refresh attempt
            // needs a re-login, so it keeps the auth-required class.
            if !api_error.body.is_empty() {
                fabro_util::printout!(printer, "{}", api_error.body);
            }
            let mut failure = anyhow!("GET {path} failed with status {}", api_error.status);
            if api_error.status == fabro_http::StatusCode::UNAUTHORIZED {
                failure = failure.classify(ExitClass::AuthRequired);
            }
            Err(failure)
        }
    }
}

/// The server-relative API path behind the user's argument. A leading
/// `/api/v1` is accepted and stripped (a path pasted from the docs
/// lands on the same resource); everything else must start with `/` —
/// the verb prefixes `{server}/api/v1` itself.
fn api_path(raw: &str) -> Result<&str> {
    let raw = raw.trim();
    let stripped = raw
        .strip_prefix("/api/v1")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .map_or(raw, |rest| if rest.is_empty() { "/" } else { rest });
    if !stripped.starts_with('/') {
        bail!(
            "path must be server-relative (start with '/'): the verb prefixes {{server}}/api/v1 itself"
        );
    }
    if stripped.chars().any(char::is_whitespace) {
        bail!("path must not contain whitespace");
    }
    if stripped.contains('#') {
        bail!("path must not contain a fragment ('#'): it is an API path, not a page URL");
    }
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_path_prefixes_and_normalizes() {
        assert_eq!(api_path("/runs?limit=3").unwrap(), "/runs?limit=3");
        assert_eq!(api_path("/runs").unwrap(), "/runs");
        assert_eq!(
            api_path("runs").unwrap_err().to_string(),
            "path must be server-relative (start with '/'): the verb prefixes {server}/api/v1 itself"
        );
    }

    #[test]
    fn api_path_strips_a_pasted_api_base() {
        assert_eq!(api_path("/api/v1/runs").unwrap(), "/runs");
        assert_eq!(api_path("/api/v1").unwrap(), "/");
        assert_eq!(api_path("/api/v1/").unwrap(), "/");
    }

    #[test]
    fn api_path_rejects_absolute_urls_fragments_and_whitespace() {
        assert!(
            api_path("https://example.com/runs")
                .unwrap_err()
                .to_string()
                .contains("server-relative")
        );
        assert!(
            api_path("/runs#frag")
                .unwrap_err()
                .to_string()
                .contains("fragment")
        );
        assert!(
            api_path("/runs x")
                .unwrap_err()
                .to_string()
                .contains("whitespace")
        );
        assert_eq!(
            api_path("/api/v1extra").unwrap(),
            "/api/v1extra",
            "a path that merely starts with the prefix text is kept verbatim, not stripped"
        );
    }
}
