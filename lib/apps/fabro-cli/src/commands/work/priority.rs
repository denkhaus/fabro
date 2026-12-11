use anyhow::{Result, bail};

use super::resolve_item_key;
use crate::args::WorkPriorityArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

/// Sets a work item's priority (denkhaus/work#1414): the CLI parity of
/// the detail page's priority dropdown, with the same validation
/// posture as `fabro work lane` — the 0-4 range is refused here, not
/// left to the server (a typo never lands as a `prio:p255` request).
pub(super) async fn priority_command(args: &WorkPriorityArgs, ctx: &CommandContext) -> Result<()> {
    if args.priority > 4 {
        bail!(
            "priority must be 0-4 (0 is the highest), got {}",
            args.priority
        );
    }
    let client = ctx.server().await?;
    let item_key = resolve_item_key(client.as_ref(), &args.project, &args.selector).await?;
    let item = client
        .priority_work_item(&args.project, &item_key, args.priority)
        .await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&item)?;
    } else {
        fabro_util::printerr!(
            printer,
            "Set {} to priority p{}.",
            item.item_key,
            args.priority
        );
    }
    Ok(())
}
