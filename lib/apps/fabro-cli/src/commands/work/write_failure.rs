//! Every work-facade WRITE failure names itself (denkhaus/work#1537).
//!
//! Retro sprint 94: three close attempts failed in one session with no
//! output the operator could act on — a rate-limit 403, a validation
//! refusal and a closure-radius refusal each cost a diagnosis round
//! because the generic error path names neither the verb that failed
//! nor what to do next. The six write verbs (close, create, update,
//! lane, link, unlink) wrap their result through [`guard`]: every
//! `Err` prints a named failure line — the verb, the subject it acted
//! on, the cause — plus a retry hint on stderr, then propagates the
//! error unchanged. Exit codes and the main diagnostic stay exactly as
//! they were; the stdout/stderr contract gains "always says why".

use fabro_client::api_failure_for;
use fabro_http::StatusCode;

/// The refusal classes a write round actually meets — work#1537's
/// finding list (the rate-limit 403, the validation refusal, the radius
/// refusal, the transport error), each with its own retry hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// 403/429 from the server or the tracker behind it.
    RateLimit,
    /// 401 — the session is missing or expired for the target.
    AuthRequired,
    /// The close radius holds open items (`close_radius_open`).
    RadiusOpen,
    /// 400/422 — the request body was refused as invalid.
    Validation,
    /// An HTTP error rides the chain: the request was attempted and the
    /// server never answered.
    Transport,
    /// No API failure and no HTTP error in the chain — the command
    /// refused itself before any request left (pre-flight validation,
    /// local IO).
    Local,
    /// Any other non-success (5xx, unknown codes).
    Other,
}

impl Refusal {
    /// Which class this error is, read off the structured `ApiFailure`
    /// the client attaches to every HTTP error (never off prose alone:
    /// the code travels in brackets in the rendered detail, so the
    /// radius refusal is matched on either surface).
    fn classify(err: &anyhow::Error) -> Self {
        // The radius refusal matches on EITHER surface first: a refusal
        // whose structured code is absent still carries the bracketed
        // code in its rendered detail (the fail-open shape the closing
        // pass greps for).
        if err.to_string().contains("[close_radius_open]") {
            return Self::RadiusOpen;
        }
        let Some(failure) = api_failure_for(err) else {
            // No structured failure. Either the request was attempted and
            // the transport failed (a reqwest error rides the chain, what
            // `?` hands the verb when the server is unreachable) — or the
            // command refused itself before any request left (pre-flight
            // validation, local IO). The chain tells them apart; guessing
            // Transport for both would send the operator chasing the
            // server for a refusal the CLI itself made.
            return if err
                .chain()
                .any(|cause| cause.downcast_ref::<fabro_http::HttpError>().is_some())
            {
                Self::Transport
            } else {
                Self::Local
            };
        };
        if failure.code.as_deref() == Some("close_radius_open") {
            return Self::RadiusOpen;
        }
        match failure.status {
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => Self::RateLimit,
            StatusCode::UNAUTHORIZED => Self::AuthRequired,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => Self::Validation,
            _ => Self::Other,
        }
    }

    /// The retry hint — one actionable sentence per class, so the
    /// operator's next move is on the failure line itself.
    fn retry_hint(self) -> &'static str {
        match self {
            Self::RateLimit => {
                "the server or tracker refused with a rate limit — wait for the window to clear, \
                 then re-run the same command"
            }
            Self::AuthRequired => {
                "run `fabro auth login` against the selected server, then re-run the same command"
            }
            Self::RadiusOpen => {
                "the closure radius holds open items — resolve or defer them, or re-run with \
                 --force to override"
            }
            Self::Validation => {
                "the request was refused as invalid — fix the named field, then re-run"
            }
            Self::Transport => {
                "the server never answered — check the server URL and `fabro auth status`, then \
                 re-run the same command"
            }
            Self::Local => {
                "the command was refused before the server answered — fix the named cause, then \
                 re-run the same command"
            }
            Self::Other => "re-run the same command; if it keeps failing, read the cause above",
        }
    }
}

/// The two failure lines for one refused write: the named head (verb,
/// subject, cause) and the indented retry hint. Pure — the failure
/// sweep test drives THIS; [`guard`] only prints.
fn lines(verb: &str, subject: &str, err: &anyhow::Error) -> [String; 2] {
    [
        format!("work {verb} failed for {subject}: {err}"),
        format!("  retry: {}", Refusal::classify(err).retry_hint()),
    ]
}

/// The write-verb guard: on `Err`, print the named failure lines to
/// stderr, then hand the error back untouched. The exit code and the
/// main diagnostic are unchanged — this adds the "always says why"
/// line, it replaces nothing.
#[expect(
    clippy::print_stderr,
    reason = "fatal error reporting before exit, the main.rs precedent"
)]
pub(super) fn guard(verb: &str, subject: &str, result: anyhow::Result<()>) -> anyhow::Result<()> {
    if let Err(err) = &result {
        for line in lines(verb, subject, err) {
            eprintln!("{line}");
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use anyhow::{Result, anyhow};
    use fabro_client::ApiFailure;
    use fabro_client::error::tag_with_failure;
    use fabro_http::StatusCode;

    use super::{Refusal, guard, lines};

    /// One refused request: a message rendered the way the client
    /// renders it (detail with the code in brackets) and an
    /// `ApiFailure` attached, exactly what `classify_api_error`
    /// produces for an HTTP refusal.
    fn refused(status: StatusCode, code: Option<&str>, detail: &str) -> anyhow::Error {
        let message = match code {
            Some(code) => format!("{detail} [{code}]"),
            None => detail.to_string(),
        };
        tag_with_failure(
            anyhow!(message),
            ApiFailure::new(status, code.map(str::to_string)),
        )
    }

    /// The named head of every line: verb, subject and cause all
    /// present, so a session log names the failed write on its own.
    fn head(verb: &str, subject: &str, err: &anyhow::Error) -> String {
        lines(verb, subject, err)[0].clone()
    }

    // The deliberate failure sweep (the item's Closes-when): every
    // refusal path triggered once, each showing a named failure line.

    #[test]
    fn the_rate_limit_403_names_itself_with_its_retry_hint() {
        let err = refused(
            StatusCode::FORBIDDEN,
            Some("forbidden"),
            "the tracker refused the write",
        );
        let lines = lines("close", "denkhaus/work#1506", &err);
        assert_eq!(
            lines[0],
            "work close failed for denkhaus/work#1506: the tracker refused the write [forbidden]"
        );
        assert!(lines[1].starts_with("  retry: "));
        assert!(lines[1].contains("rate limit"), "{}", lines[1]);
        assert_eq!(Refusal::classify(&err), Refusal::RateLimit);
    }

    #[test]
    fn the_rate_limit_429_is_the_same_class() {
        let err = refused(StatusCode::TOO_MANY_REQUESTS, None, "too many requests");
        assert_eq!(Refusal::classify(&err), Refusal::RateLimit);
    }

    #[test]
    fn the_validation_refusal_names_the_fix_and_re_run() {
        let err = refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("invalid_request"),
            "the reason must not be empty",
        );
        let lines = lines("create", "a title", &err);
        assert!(
            lines[0].starts_with("work create failed for a title: "),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("invalid"), "{}", lines[1]);
        assert_eq!(Refusal::classify(&err), Refusal::Validation);
    }

    #[test]
    fn the_400_bad_request_is_a_validation_refusal() {
        let err = refused(StatusCode::BAD_REQUEST, None, "malformed selector");
        assert_eq!(Refusal::classify(&err), Refusal::Validation);
    }

    #[test]
    fn the_closure_radius_refusal_is_matched_on_the_code() {
        let err = refused(
            StatusCode::CONFLICT,
            Some("close_radius_open"),
            "the closure radius holds open items",
        );
        let lines = lines("close", "denkhaus/work#1537", &err);
        assert!(
            lines[0].contains("close_radius_open"),
            "the stable code travels in the line: {}",
            lines[0]
        );
        assert!(lines[1].contains("radius"), "{}", lines[1]);
        assert_eq!(Refusal::classify(&err), Refusal::RadiusOpen);
    }

    #[test]
    fn the_closure_radius_refusal_is_matched_on_the_bracketed_prose_too() {
        // A refusal whose structured code is absent but whose rendered
        // detail carries the bracketed code (the fail-open shape the
        // closing pass greps for) still classifies as the radius.
        let err = anyhow!("the closure radius holds open items [close_radius_open]");
        assert_eq!(Refusal::classify(&err), Refusal::RadiusOpen);
    }

    #[test]
    fn the_auth_refusal_names_the_login_hint() {
        let err = refused(
            StatusCode::UNAUTHORIZED,
            Some("authentication_required"),
            "Authentication required.",
        );
        let lines = lines("lane", "denkhaus/work#1463", &err);
        assert!(lines[1].contains("auth login"), "{}", lines[1]);
        assert_eq!(Refusal::classify(&err), Refusal::AuthRequired);
    }

    #[test]
    fn the_transport_error_is_the_http_error_in_the_chain() {
        // A real transport error: the request was attempted against a
        // dead port and reqwest failed it — the chain carries the
        // reqwest::Error, exactly what `?` hands the verb.
        let send = fabro_http::BlockingHttpClientBuilder::new()
            .no_proxy()
            .build()
            .expect("the test client builds")
            .get("http://127.0.0.1:1/")
            .send();
        let err = match send {
            Ok(response) => panic!("the dead port answered: {response:?}"),
            Err(err) => anyhow::Error::new(err),
        };
        let lines = lines("link", "denkhaus/work#1509", &err);
        assert!(lines[1].contains("never answered"), "{}", lines[1]);
        assert_eq!(Refusal::classify(&err), Refusal::Transport);
    }

    #[test]
    fn a_pre_flight_refusal_is_local_not_transport() {
        // The verbs refuse some writes before any request leaves (empty
        // reason, unknown lane) — a bare anyhow refusal with no HTTP
        // error in the chain. The transport hint would send the operator
        // chasing the server for a refusal the CLI itself made.
        let err = anyhow!("a close reason is required — pass --reason \"<evidence>\"");
        let lines = lines("close", "denkhaus/work#12", &err);
        assert!(
            lines[1].contains("before the server answered"),
            "{}",
            lines[1]
        );
        assert_eq!(Refusal::classify(&err), Refusal::Local);
    }

    #[test]
    fn the_other_class_still_names_verb_subject_and_cause() {
        let err = refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("server_error"),
            "Server exploded.",
        );
        let head = head("unlink", "denkhaus/work#1", &err);
        for expected in [
            "work unlink failed for",
            "denkhaus/work#1",
            "Server exploded.",
        ] {
            assert!(head.contains(expected), "the head names {expected}: {head}");
        }
        assert_eq!(Refusal::classify(&err), Refusal::Other);
    }

    #[test]
    fn guard_passes_success_through_silent_and_unchanged() -> Result<()> {
        // A green write never prints: the guard's Ok arm is identity.
        // (The print itself is eprintln — in-process capture is not
        // available; the sweep above pins WHAT prints, this pins that
        // nothing extra happens on success.)
        guard("close", "denkhaus/work#1", Ok(()))
    }

    #[test]
    fn guard_hands_the_error_back_unchanged() {
        // The exit code and the main diagnostic come from the ORIGINAL
        // error object — the guard must not wrap, replace or drop it.
        let err = anyhow!("boom");
        let passed = guard("update", "denkhaus/work#2", Err(err)).unwrap_err();
        assert_eq!(passed.to_string(), "boom");
    }
}
