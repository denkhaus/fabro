use serde::{Deserialize, Serialize};

use crate::{FailureDetail, FailureReason};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunFailure {
    pub reason: FailureReason,
    pub detail: FailureDetail,
}

/// Fork (fabro-986b): classify a failure as quota-rate-limit class. The
/// engine-side quota park (ADR-0021) records `SoftStop` +
/// transient-infra + a `rate_limit` signature; server-side gates and
/// the automation breaker exemption key off this predicate. The
/// `SoftStop` reason is the failure-RECORD classification (work#1995
/// kept it for the record class and the historical wire shape — a
/// soft stop's run STATUS parks `Blocked { soft_stop }`, but its
/// recorded failure still names the soft-stop class).
pub fn is_quota_rate_limit_failure(failure: &RunFailure) -> bool {
    use crate::outcome::FailureCategory;

    failure.reason == FailureReason::SoftStop
        && failure.detail.category == FailureCategory::TransientInfra
        && failure
            .detail
            .signature
            .as_ref()
            .is_some_and(|signature| signature.as_str().contains("rate_limit"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{FailureCategory, FailureDetail, FailureReason, RunFailure};

    #[test]
    fn run_failure_wraps_failure_detail_with_reason() {
        let detail = FailureDetail::new("ACP turn failed", FailureCategory::Deterministic);
        let failure = RunFailure {
            reason: FailureReason::WorkflowError,
            detail,
        };

        let value = serde_json::to_value(&failure).expect("run failure should serialize");

        assert_eq!(value["reason"], "workflow_error");
        assert_eq!(value["detail"]["message"], "ACP turn failed");
        assert_eq!(value["detail"]["category"], "deterministic");
        assert_eq!(
            value,
            json!({
                "reason": "workflow_error",
                "detail": {
                    "message": "ACP turn failed",
                    "category": "deterministic"
                }
            })
        );
    }

    /// work#1995: the quota-rate-limit class still keys on the SoftStop
    /// reason (the failure-record class) with the TransientInfra category
    /// and the `rate_limit` signature — the run status parks
    /// `blocked(soft_stop)`, the record keeps the class.
    #[test]
    fn quota_rate_limit_classifies_on_reason_category_and_signature() {
        let quota = |reason: FailureReason, signature: Option<&str>| RunFailure {
            reason,
            detail: {
                let mut detail =
                    FailureDetail::new("window closed", FailureCategory::TransientInfra);
                detail.signature = signature.map(|s| crate::FailureSignature(s.to_string()));
                detail
            },
        };
        assert!(
            super::is_quota_rate_limit_failure(&quota(
                FailureReason::SoftStop,
                Some("api_transient|rate_limit")
            )),
            "soft-stop + transient infra + rate_limit signature is the quota class"
        );
        assert!(
            !super::is_quota_rate_limit_failure(&quota(
                FailureReason::SoftStop,
                Some("api_transient|timeout")
            )),
            "a non-rate-limit signature is not the quota class"
        );
        assert!(
            !super::is_quota_rate_limit_failure(&quota(FailureReason::SoftStop, None)),
            "no signature is not the quota class"
        );
        assert!(
            !super::is_quota_rate_limit_failure(&quota(
                FailureReason::TransientInfra,
                Some("api_transient|rate_limit")
            )),
            "the reason gates the class"
        );
    }
}
