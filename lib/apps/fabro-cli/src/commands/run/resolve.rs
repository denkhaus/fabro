//! `fabro run resolve <run-id>` (denkhaus/work#2081): the CLI twin of
//! the run-resolve door — settle another run's resumable park (a
//! `blocked(parked)`, `blocked(soft_stop)`, or `blocked(quota_rate_limit)`
//! run whose worker concluded) to the terminal verdict the target's own
//! recorded conclusion named, without spawning a worker. The adjudicator
//! settle stage drives this door for parks whose work item closed; the
//! server's workflow grant allowlist (`run_resolve` under
//! `[run.grants]`, ADR-0052) is the gate, and the door itself refuses
//! every non-park shape. The target run is always explicit — a run
//! resolving itself is refused by the door.

use anyhow::Result;
use fabro_util::printer::Printer;

use crate::args::RunResolveArgs;
use crate::command_context::CommandContext;
use crate::commands::resolve_run_id;
use crate::shared::print_json_pretty;

pub(super) async fn resolve_command(
    args: &RunResolveArgs,
    base_ctx: &CommandContext,
) -> Result<()> {
    let ctx = base_ctx.with_target(&args.server)?;
    let client = ctx.server().await?;
    let run_id = resolve_run_id(&client, &args.run_id).await?;
    let result = client.resolve_parked_run(&run_id).await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&result)?;
    } else {
        let settled = if result.park_settled {
            "resolved"
        } else {
            "already terminal"
        };
        fabro_util::printout!(
            printer,
            "run {} {} ({} by run {})",
            result.run_id,
            settled,
            result.terminal_status,
            result.by_run
        );
    }
    Ok(())
}
