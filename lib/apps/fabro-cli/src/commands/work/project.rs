use anyhow::Result;

use crate::args::{WorkProjectCommand, WorkProjectNamespace};
use crate::command_context::CommandContext;

pub(crate) async fn dispatch(ns: WorkProjectNamespace, ctx: &CommandContext) -> Result<()> {
    match ns.command {
        WorkProjectCommand::Delete(args) => delete::delete_command(&args, ctx).await,
    }
}

/// The project facade's verb modules.
mod delete {
    use anyhow::{Context as _, Result};

    use crate::args::WorkProjectDeleteArgs;
    use crate::command_context::CommandContext;

    /// Deletes a work project (denkhaus/work#1832): the operator's door
    /// for a project the line no longer wants — a migration leftover, a
    /// rehearsal. The server removes the record, the materialized view
    /// and the project's claim ledger, and refuses, fail-closed, while a
    /// live claim holds an item (the refusal names the count and the
    /// release door). It never touches the tracker repository on the
    /// forge: the issues and labels stay, and archiving that repository
    /// is an operator decision this verb names and leaves alone.
    pub(super) async fn delete_command(
        args: &WorkProjectDeleteArgs,
        ctx: &CommandContext,
    ) -> Result<()> {
        let client = ctx.server().await?;
        client
            .delete_work_project(&args.project)
            .await
            .with_context(|| format!("deleting work project {}", args.project))?;

        let printer = ctx.printer();
        fabro_util::printerr!(
            printer,
            "Deleted work project {} — its record, view and claim ledger are gone.",
            args.project
        );
        fabro_util::printerr!(
            printer,
            "The tracker repository on the forge was not touched; archiving it is your call."
        );
        Ok(())
    }
}
