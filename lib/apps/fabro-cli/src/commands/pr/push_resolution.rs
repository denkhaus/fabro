//! `fabro pr push-resolution <id> <sha> --repo <owner/name>`
//! (denkhaus/work#1869): the CLI twin of the `fabro_pr_push_resolution`
//! agent tool — one endpoint, one authorization, the tool's validation
//! verbatim. The resolve pass lands a conflict resolution on a session
//! pull request's head branch through this door; the server transfers
//! the objects from the calling run's checkout itself and pushes with
//! its own credentials, refusing closed or merged pull requests, ones
//! without the `merge:enabled` label, a head branch equal to the base
//! or under `fabro/run/`, and every non-fast-forward push.

use std::sync::Arc;

use anyhow::Result;
use fabro_tool::FabroToolBackend;
use fabro_tool::fabro_client::ClientBackend;
// Types by name (AGENTS.md import style); the FUNCTIONS stay
// module-qualified: pr_push_resolution::pr_push_resolution,
// pr_push_resolution::pr_push_resolution_text.
use fabro_tool::pr_push_resolution;

use crate::args::PrPushResolutionArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

pub(super) async fn push_resolution_command(
    args: &PrPushResolutionArgs,
    base_ctx: &CommandContext,
) -> Result<()> {
    let validated = pr_push_resolution::ValidatedPrPushResolution::try_from(
        pr_push_resolution::FabroPrPushResolutionParams {
            pull_request: args.id.clone(),
            repo:         args.repo.clone(),
            commit:       args.commit.clone(),
        },
    )?;

    let ctx = base_ctx.with_target(&args.server)?;
    let client = ctx.server().await?;
    let backend: Arc<dyn FabroToolBackend> = Arc::new(ClientBackend::new(client));
    let result = pr_push_resolution::pr_push_resolution(backend, validated).await?;

    if ctx.json_output() {
        print_json_pretty(&result)?;
    } else {
        fabro_util::printout!(
            ctx.printer(),
            "{}",
            pr_push_resolution::pr_push_resolution_text(&result)
        );
    }
    Ok(())
}
