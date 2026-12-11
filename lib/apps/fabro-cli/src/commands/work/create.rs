use anyhow::{Result, bail};

use super::{lane_label, project_row};
use crate::args::WorkCreateArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

/// Files one work item. Text mode prints the new key alone so a script can
/// capture it (`key=$(fabro work create …)`); nothing else goes to stdout.
pub(super) async fn create_command(args: &WorkCreateArgs, ctx: &CommandContext) -> Result<()> {
    let title = args.title.trim();
    if title.is_empty() {
        bail!("the item title must not be empty");
    }
    let body = read_body(args)?;
    if body.trim().is_empty() {
        bail!("the item body must not be empty");
    }

    let client = ctx.server().await?;
    let mut labels: Vec<String> = Vec::new();
    if let Some(lane) = args.lane.as_deref() {
        let project = project_row(&client, &args.project).await?;
        labels.push(lane_label(&project, lane)?);
    }
    // Structured vocabulary: --type/--priority are REQUIRED and DERIVE
    // the standard labels, so a caller never hand-spells them (the
    // review-item filing incident: unprefixed `bug`/`task` labels needed
    // a gh cleanup pass). Mandatory on every filing (work#2026): the
    // server refuses a create without both families, and the refusal
    // names the missing ones. An explicit --label carrying a DIFFERENT
    // value of the same family is a hard error — silent disagreement
    // would file two labels of one family.
    let type_label = format!("type:{}", args.item_type);
    reject_conflicting_family(&args.labels, "type", &type_label)?;
    labels.push(type_label);
    let priority_label = format!("prio:p{}", args.priority);
    reject_conflicting_family(&args.labels, "prio", &priority_label)?;
    labels.push(priority_label);
    labels.extend(args.labels.iter().cloned());

    // The observation refs (ADR-0044: filing IS linking): `<runId>:<seq>`
    // parses to the canonical type; a malformed ref refuses the WHOLE
    // create — never an unlinked item.
    let mut observations = Vec::with_capacity(args.observations.len());
    for reference in &args.observations {
        let (run_raw, seq_raw) = reference.rsplit_once(':').ok_or_else(|| {
            anyhow::anyhow!(
                "`{reference}` is not an observation ref — pass `<runId>:<seq>` (e.g. \
                 01M7DSR5FS6WXSEGT1JZRNHR3K:13)"
            )
        })?;
        let run_id = run_raw
            .parse()
            .map_err(|_| anyhow::anyhow!("`{run_raw}` is not a run id"))?;
        let seq: u64 = seq_raw
            .parse()
            .map_err(|_| anyhow::anyhow!("`{seq_raw}` is not a record seq"))?;
        observations.push(fabro_types::ObservationRef { run_id, seq });
    }

    let item = client
        .create_work_item(&args.project, title, &body, labels, None, observations)
        .await?;

    let printer = ctx.printer();
    if ctx.json_output() {
        print_json_pretty(&item)?;
    } else {
        fabro_util::printout!(printer, "{}", item.item_key);
    }
    Ok(())
}

/// One label family (type:/prio:) may carry exactly one value: a raw
/// `--label` that names a DIFFERENT value of a family a structured flag
/// already set is a hard error, the identical value passes (it dedups
/// server-side).
fn reject_conflicting_family(raw_labels: &[String], family: &str, derived: &str) -> Result<()> {
    let prefix = format!("{family}:");
    for label in raw_labels {
        if label.starts_with(&prefix) && label != derived {
            bail!(
                "conflicting {family} labels: --label {label:?} contradicts {derived:?} \
                 (drop the raw label or align it)"
            );
        }
    }
    Ok(())
}

/// `--body` for short items, `--body-file` (or `-` for stdin) for real
/// bodies: tracker text must never travel through a shell command line.
fn read_body(args: &WorkCreateArgs) -> Result<String> {
    super::read_optional_body(args.body.as_deref(), args.body_file.as_deref())?
        .ok_or_else(|| anyhow::anyhow!(super::BODY_INPUT_REFUSAL))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::{read_body, reject_conflicting_family};
    use crate::args::{Cli, Commands, WorkCommand, WorkCreateArgs, WorkItemTypeArg};

    fn create_args(body: Option<&str>, body_file: Option<&str>) -> WorkCreateArgs {
        WorkCreateArgs {
            project:      "fabro".to_string(),
            title:        "a title".to_string(),
            body:         body.map(str::to_string),
            body_file:    body_file.map(Into::into),
            lane:         None,
            item_type:    WorkItemTypeArg::Bug,
            priority:     1,
            labels:       Vec::new(),
            observations: Vec::new(),
        }
    }

    /// The mandatory filing flags (work#2026): a `work create` without
    /// --priority AND --type is refused at the boundary, and the clap
    /// refusal names BOTH flags. The flags derive the prio:/type: labels
    /// — no silent default remains.
    #[test]
    fn a_create_without_priority_and_type_is_refused_naming_both_flags() {
        let base = [
            "fabro",
            "work",
            "create",
            "--project",
            "fabro",
            "--title",
            "a title",
            "--body",
            "the spec",
        ];
        let Err(error) = Cli::try_parse_from(base) else {
            panic!("no flags is refused");
        };
        let message = error.to_string();
        assert!(message.contains("--priority"), "{message}");
        assert!(message.contains("--type"), "{message}");

        let Err(error) = Cli::try_parse_from(
            base.iter()
                .copied()
                .chain(["--priority", "2"])
                .collect::<Vec<_>>(),
        ) else {
            panic!("priority alone is refused");
        };
        let message = error.to_string();
        assert!(message.contains("--type"), "{message}");

        let parsed = Cli::try_parse_from(
            base.iter()
                .copied()
                .chain(["--priority", "2", "--type", "bug"])
                .collect::<Vec<_>>(),
        )
        .expect("both flags parse");
        let Commands::Work(ns) = *parsed.command.expect("the command parses") else {
            panic!("the work facade parses");
        };
        let WorkCommand::Create(args) = ns.command else {
            panic!("create parses");
        };
        assert_eq!(args.priority, 2);
        assert!(matches!(args.item_type, WorkItemTypeArg::Bug));
    }

    /// The 0-4 window is enforced at the boundary: a priority outside it
    /// never parses (and can therefore never file a `prio:pN` label
    /// outside the vocabulary).
    #[test]
    fn a_priority_outside_the_0_4_window_is_refused() {
        assert!(
            Cli::try_parse_from([
                "fabro",
                "work",
                "create",
                "--project",
                "fabro",
                "--title",
                "a title",
                "--body",
                "the spec",
                "--priority",
                "5",
                "--type",
                "bug",
            ])
            .is_err(),
            "priority 5 is refused"
        );
    }

    #[test]
    fn the_body_comes_from_the_flag_or_the_file() -> anyhow::Result<()> {
        assert_eq!(read_body(&create_args(Some("inline"), None))?, "inline");

        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"from a file\n")?;
        let path = file.path().to_str().expect("utf-8 temp path");
        let body = read_body(&create_args(None, Some(path)))?;
        assert_eq!(body, "from a file\n");
        Ok(())
    }

    #[test]
    fn one_label_family_carries_exactly_one_value() {
        // the identical raw label passes (dedup is the server's)
        assert!(reject_conflicting_family(&["type:bug".to_string()], "type", "type:bug").is_ok());
        assert!(reject_conflicting_family(&[], "prio", "prio:p1").is_ok());
        // a DIFFERENT value of the same family is a hard error naming both
        let error = reject_conflicting_family(&["type:task".to_string()], "type", "type:bug")
            .expect_err("a contradicting family label is refused");
        let message = error.to_string();
        assert!(message.contains("type:task"), "{message}");
        assert!(message.contains("type:bug"), "{message}");
    }

    #[test]
    fn a_missing_body_is_refused_with_both_inputs_named() {
        let error = read_body(&create_args(None, None)).expect_err("no body input is refused");
        let message = error.to_string();
        assert!(message.contains("--body"), "{message}");
        assert!(message.contains("--body-file"), "{message}");
    }
}
