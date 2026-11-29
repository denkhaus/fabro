use anyhow::{Context as _, Result, bail};

use super::resolve_item_key;
use crate::args::WorkReleaseArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

/// The reason a release carries when the operator passes none: the
/// platform record, the claim event, and the cleared tracker label all
/// travel off the reason, so a silent release never reads as an accident.
const DEFAULT_REASON: &str = "released by operator (fabro work release)";

/// Releases the item's live claim(s) back to the queue
/// (denkhaus/work#1774).
///
/// The run end is claim-blind by design (HOLD-UNTIL-ADJUDICATION): a
/// terminal run keeps its claim until the adjudicator verdicts (the
/// reconciler releases on a refused verdict), the close door
/// lands-or-releases, or the operator releases through THIS verb — the
/// door the lock verb names when it refuses ("release it before
/// locking"). The claims read door lists the live claims; every claim
/// the item holds releases, each one reported, so a double-claimed item
/// (the defect this verb exists for) frees fully and the next lock
/// attempt stands a chance.
pub(super) async fn release_command(args: &WorkReleaseArgs, ctx: &CommandContext) -> Result<()> {
    let client = ctx.server().await?;
    let item_key = resolve_item_key(client.as_ref(), &args.project, &args.selector).await?;
    let live = client
        .list_work_claims(&args.project)
        .await
        .with_context(|| format!("reading the live claims of project {}", args.project))?;
    let mut claims: Vec<_> = live
        .iter()
        .filter(|claim| claim.item_key == item_key)
        .collect();
    claims.sort_by_key(|a| a.granted_at);
    if claims.is_empty() {
        bail!(
            "item {item_key} holds no live claim — nothing to release (the live ledger: \
             `fabro work claims --project {}`)",
            args.project
        );
    }
    let reason = args
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or(DEFAULT_REASON);

    let mut released = Vec::with_capacity(claims.len());
    for claim in &claims {
        let released_claim = client
            .release_work_claim(claim.claim_id.to_string().as_str(), reason)
            .await
            .with_context(|| format!("releasing claim {} of item {item_key}", claim.claim_id))?;
        released.push(released_claim);
    }

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&released)?;
    } else {
        for claim in &released {
            fabro_util::printerr!(
                printer,
                "Released {} claim {} (run {}) — the item is grantable again.",
                claim.item_key,
                claim.claim_id,
                claim.run_id
            );
        }
    }
    Ok(())
}
