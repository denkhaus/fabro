use anyhow::Result;
use fabro_util::terminal::Styles;

use super::remote_workflow::Interruption;
use crate::args::RunArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;
#[cfg(feature = "sleep_inhibitor")]
use crate::sleep_inhibitor;

pub(crate) async fn execute(mut args: RunArgs, base_ctx: &CommandContext) -> Result<()> {
    let styles: &'static Styles = Box::leak(Box::new(Styles::detect_stderr()));
    let printer = base_ctx.printer();
    let ctx = base_ctx.with_target(&args.target)?;
    args.verbose = args.verbose || ctx.verbose();

    // The workflow positional is enforced HERE, not by clap: `fabro run`
    // carries the orchestration verbs as optional subcommands
    // (`fabro run mark`, ADR-0039 stage D), and a `required = true`
    // positional would demand a workflow beside every verb.
    if args.workflow.is_none() {
        anyhow::bail!(
            "the workflow is required — pass a workflow name, path, or \
             OWNER/REPO[@REF]:WORKFLOW (the orchestration verbs are subcommands: \
             `fabro run mark`, `fabro run queue`)"
        );
    }

    let quiet = args.detach;
    let prevent_idle_sleep = ctx.user_settings().cli.exec.prevent_idle_sleep;
    // Ctrl-C stays owned here through start; `attach` installs its own listener.
    let interruption = Interruption::for_run_args(&args);
    let (created_run, client) = interruption
        // Box::pin keeps the guarded future off the clippy large-futures
        // budget (create/start carry big futures; the box shrinks this
        // one below the limit).
        .guard(Box::pin(async {
            let created_run = Box::pin(super::create::create_run(
                &ctx,
                &args,
                styles,
                &interruption,
            ))
            .await?;

            if !quiet {
                fabro_util::printerr!(
                    printer,
                    "    {} {}",
                    styles.dim.apply_to("Run:"),
                    styles.dim.apply_to(&created_run.run_id),
                );
            }

            let client = ctx.server().await?;
            super::start::start_run_with_client(&client, &created_run.run_id, false).await?;
            Ok((created_run, client))
        }))
        .await?;

    #[cfg(feature = "sleep_inhibitor")]
    let _sleep_guard = sleep_inhibitor::guard(prevent_idle_sleep);

    #[cfg(not(feature = "sleep_inhibitor"))]
    let _ = prevent_idle_sleep;

    let json = ctx.json_output();
    if args.detach {
        if json {
            print_json_pretty(&serde_json::json!({ "run_id": created_run.run_id }))?;
        } else {
            fabro_util::printout!(printer, "{}", created_run.run_id);
        }
    } else {
        let exit_code = Box::pin(super::attach::attach_run_with_client(
            &client,
            &created_run.run_id,
            true,
            styles,
            json,
            ctx.verbose(),
            printer,
        ))
        .await?;
        if !json {
            Box::pin(super::output::print_run_summary_with_client(
                &client,
                &created_run.run_id,
                styles,
                printer,
            ))
            .await?;
        }
        if exit_code != std::process::ExitCode::SUCCESS {
            std::process::exit(1);
        }
    }

    Ok(())
}
