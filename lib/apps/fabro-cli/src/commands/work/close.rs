use anyhow::Result;

use super::resolve_item_key;
use crate::args::WorkCloseArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

pub(super) async fn close_command(args: &WorkCloseArgs, ctx: &CommandContext) -> Result<()> {
    // A close without evidence is no close (retro finding 2026-10-26: a
    // raced write closed an item with an EMPTY reason and nothing went
    // red — the boundary refuses empty/whitespace before any server call,
    // mirroring the update verb's empty-edit refusal).
    let reason = args.reason.trim();
    if reason.is_empty() {
        anyhow::bail!(
            "a close reason is required — pass --reason \"<evidence>\" (run ids, PR, commit)"
        );
    }
    let client = ctx.server().await?;
    let item_key = resolve_item_key(client.as_ref(), &args.project, &args.selector).await?;
    let response = client
        .close_work_item(&args.project, &item_key, reason, args.force)
        .await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&response)?;
    } else {
        fabro_util::printerr!(
            printer,
            "Closed {} ({}).",
            response.item.item_key,
            response.item.state
        );
        // A forced close stays visible: every overridden open item is
        // named here (ADR-0038 — the override is an act, not a silence).
        for overridden in &response.overridden_radius {
            fabro_util::printerr!(
                printer,
                "  overridden open radius item: {} ({})",
                overridden.item_key,
                overridden.title
            );
        }
        // Soft residuals (work#1434): painpoint- and deferred-born links
        // the close passed over — the pointer note, never silent.
        for residual in &response.residual_radius {
            fabro_util::printerr!(
                printer,
                "  residual pointer (painpoint/deferred-born, did not block): {} ({})",
                residual.item_key,
                residual.title
            );
        }
        // Unchecked task-list parts the force flag rode over
        // (denkhaus/work#1552): a deferred half stays named in the
        // close, never silently gone.
        for part in &response.unchecked_parts {
            fabro_util::printerr!(printer, "  overridden unchecked task-list part: {part}");
        }
    }
    Ok(())
}
