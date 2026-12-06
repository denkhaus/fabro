//! `fabro run queue` (ADR-0039 stage D, denkhaus/work#1107): the
//! adjudication queue — terminal runs whose latest verdict on the field
//! is not settled (pending or parked; `enabled` and `refused` runs have
//! left). The fast-path script reads its worklist here; each entry
//! carries the work item of the run's latest claim and, for parked
//! runs, the open-escalation marker (stage D part 2).

use anyhow::Result;
use cli_table::{Cell, CellStruct, Style, Table};
use fabro_tool::{FabroOrchestrationField, FabroSettledVerdict};
use fabro_types::OrchestrationField;
use fabro_util::printer::Printer;
use fabro_util::terminal::Styles;

use crate::args::RunQueueArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

pub(super) async fn queue_command(args: &RunQueueArgs, base_ctx: &CommandContext) -> Result<()> {
    let field = match args.field.trim() {
        "merge" => OrchestrationField::Merge,
        "closable" => OrchestrationField::Closable,
        other => anyhow::bail!(
            "`{other}` is not an orchestration field — the fields are merge (the \
             adjudicator's pass-one queue) and closable (the merger's)"
        ),
    };
    let verdict = match args.verdict.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            let parsed: FabroSettledVerdict = trimmed.parse().map_err(|_| {
                anyhow::anyhow!(
                    "`{trimmed}` is not a settled verdict — the filter accepts enabled, \
                     refused, or verified (pending and parked runs are the queue's default \
                     anti-join)"
                )
            })?;
            Some(parsed.into())
        }
    };
    // The other-field requirement (work#1126): `<field>=<verdict>`,
    // door-symmetric with the tool twin's validation.
    let requires = match args.requires.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                if verdict.is_some() {
                    anyhow::bail!(
                        "--requires belongs to the unsettled anti-join — it cannot combine \
                         with --verdict (the settled read flips the join; the requirement has \
                         no meaning there)"
                    );
                }
                let (raw_field, raw_verdict) = trimmed.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!(
                        "`{trimmed}` is not a field=verdict pair — the requirement reads, for \
                         example, merge=enabled"
                    )
                })?;
                let parsed_field: FabroOrchestrationField = raw_field.parse().map_err(|_| {
                    anyhow::anyhow!(
                        "`{raw_field}` is not an orchestration field — the fields are merge \
                             and closable"
                    )
                })?;
                let required_field = match parsed_field {
                    FabroOrchestrationField::Merge => OrchestrationField::Merge,
                    FabroOrchestrationField::Closable => OrchestrationField::Closable,
                };
                if required_field == field {
                    anyhow::bail!(
                        "the requirement must name the OTHER field — `{raw_field}` is the \
                         queue's own field (a run settled on it has already left the anti-join)"
                    );
                }
                // The requirement stays the merger's pair (`enabled` or
                // `refused`): a `verified` park is the closing pass's
                // own worklist (`--verdict verified`), never a
                // requirement — so it is refused BEFORE the parse, by
                // name, teaching the filter it belongs to.
                if raw_verdict.trim() == "verified" {
                    anyhow::bail!(
                        "`verified` is not a requirement — read it as the settled filter \
                         (--field merge --verdict verified), the closing pass's second worklist"
                    );
                }
                let parsed_verdict: FabroSettledVerdict = raw_verdict.parse().map_err(|_| {
                    anyhow::anyhow!(
                        "`{raw_verdict}` is not a settled verdict — the requirement accepts \
                             enabled or refused (pending is absence, parked re-enters the queue \
                             by itself)"
                    )
                })?;
                Some((required_field, parsed_verdict.into()))
            }
        }
    };
    let workflow = match args.workflow.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!(
                    "--workflow is blank — pass a workflow slug (for example develop) or drop \
                     the flag to read every workflow's queue"
                );
            }
            Some(trimmed)
        }
    };
    let ctx = base_ctx.with_target(&args.server)?;
    let client = ctx.server().await?;
    let queue = client.run_queue(field, workflow, verdict, requires).await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&queue)?;
        return Ok(());
    }
    if queue.data.is_empty() {
        fabro_util::printout!(
            printer,
            "The {} queue is empty — every terminal run carries a settled verdict.",
            field
        );
        return Ok(());
    }

    let styles = Styles::detect_stdout();
    let use_color = styles.use_color;
    let title: Vec<CellStruct> = vec![
        "RUN".cell().bold(use_color),
        "WORKFLOW".cell().bold(use_color),
        "STATUS".cell().bold(use_color),
        "WORK ITEM".cell().bold(use_color),
        "VERDICT".cell().bold(use_color),
        "ACCEPTANCE".cell().bold(use_color),
        "TITLE".cell().bold(use_color),
    ];
    let rows: Vec<Vec<CellStruct>> = queue
        .data
        .iter()
        .map(|entry| {
            vec![
                entry.run.id.to_string().cell().bold(use_color),
                entry.run.workflow.slug.clone().unwrap_or_default().cell(),
                entry.run.lifecycle.status.to_string().cell(),
                entry
                    .work_item
                    .clone()
                    .unwrap_or_else(|| "—".to_string())
                    .cell(),
                entry.verdict.to_string().cell(),
                entry
                    .acceptance
                    .as_ref()
                    .map_or_else(|| "—".to_string(), ToString::to_string)
                    .cell(),
                entry.run.title.clone().cell(),
            ]
        })
        .collect();
    print_run_table(printer, use_color, title, rows)
}

/// Render the queue table (the work list's print_table shape, local to
/// the run facade).
fn print_run_table(
    printer: Printer,
    use_color: bool,
    title: Vec<CellStruct>,
    rows: Vec<Vec<CellStruct>>,
) -> Result<()> {
    let color_choice = if use_color {
        cli_table::ColorChoice::Auto
    } else {
        cli_table::ColorChoice::Never
    };
    let table = rows.table().title(title).color_choice(color_choice);
    fabro_util::printout!(printer, "{}", table.display()?);
    Ok(())
}
