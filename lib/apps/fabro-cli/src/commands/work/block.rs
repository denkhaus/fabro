use anyhow::Result;

use super::resolve_item_key;
use crate::args::WorkBlockArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

/// Adds a Blocked-By dependency edge (denkhaus/work#1682): the item is
/// not claimable (the pool skips it, the grant door refuses it) and not
/// closable while the blocker is open; a closed blocker is inert. The
/// server refuses a worker principal (the lane-move posture), an edge
/// that would close a cycle (the message names the chain), and an edge
/// naming the item itself.
pub(super) async fn block_command(args: &WorkBlockArgs, ctx: &CommandContext) -> Result<()> {
    let client = ctx.server().await?;
    let item_key = resolve_item_key(client.as_ref(), &args.project, &args.selector).await?;
    let blocked_by = resolve_item_key(client.as_ref(), &args.project, &args.on).await?;
    let item = client
        .block_work_item(&args.project, &item_key, &blocked_by)
        .await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&item)?;
    } else {
        let blockers = if item.blocked_by.is_empty() {
            "nothing".to_string()
        } else {
            item.blocked_by.join(", ")
        };
        fabro_util::printerr!(
            printer,
            "Blocked {} on {} — claiming and closing are refused while the blocker is open.",
            item.item_key,
            blockers
        );
    }
    Ok(())
}

/// Removes a Blocked-By dependency edge (denkhaus/work#1682): the item
/// becomes grantable and closable again — its other edges, if any, still
/// apply. Removing an absent edge succeeds.
pub(super) async fn unblock_command(args: &WorkBlockArgs, ctx: &CommandContext) -> Result<()> {
    let client = ctx.server().await?;
    let item_key = resolve_item_key(client.as_ref(), &args.project, &args.selector).await?;
    let blocked_by = resolve_item_key(client.as_ref(), &args.project, &args.on).await?;
    let item = client
        .unblock_work_item(&args.project, &item_key, &blocked_by)
        .await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&item)?;
    } else {
        let blockers = if item.blocked_by.is_empty() {
            "no remaining blockers".to_string()
        } else {
            format!("still blocked by {}", item.blocked_by.join(", "))
        };
        fabro_util::printerr!(
            printer,
            "Unblocked {} from {} — the item is grantable and closable again ({}).",
            item.item_key,
            blocked_by,
            blockers
        );
    }
    Ok(())
}
