use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fabro_config::{CliLayer, CliLoggingLayer, CliOutputLayer, CliUpdatesLayer};
use fabro_server::serve::DEFAULT_TCP_PORT;
use fabro_static::EnvVars;
use fabro_types::settings::cli::{OutputFormat, OutputVerbosity};
use fabro_types::settings::run::MergeStrategy;
use fabro_types::{AskFabroCapability, GitHubRepositorySlug, PermissionLevel};
use fabro_util::printer::Printer;
use lithos_llm::catalog::ProviderId;
use lithos_llm::types::ReasoningEffort;

pub(crate) const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FABRO_GIT_SHA"),
    " ",
    env!("FABRO_BUILD_DATE"),
    env!("FABRO_BUILD_PROFILE_SUFFIX"),
    ")"
);

#[derive(Parser)]
#[command(name = "fabro", version, long_version = LONG_VERSION)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) globals: GlobalArgs,

    #[command(subcommand)]
    pub(crate) command: Option<Box<Commands>>,
}

impl Cli {
    pub(crate) fn parse() -> Self {
        <Self as Parser>::parse()
    }

    #[cfg(test)]
    pub(crate) fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        <Self as Parser>::try_parse_from(args)
    }
}

#[derive(Args)]
pub(crate) struct GlobalArgs {
    /// Output as JSON
    #[arg(long, global = true, env = EnvVars::FABRO_JSON, value_parser = clap::builder::BoolishValueParser::new())]
    pub json: bool,

    /// Enable DEBUG-level logging (default is INFO)
    #[arg(long, global = true, env = EnvVars::FABRO_DEBUG, value_parser = clap::builder::BoolishValueParser::new())]
    pub debug: bool,

    /// Disable automatic upgrade check
    #[arg(long, global = true, env = EnvVars::FABRO_NO_UPGRADE_CHECK, value_parser = clap::builder::BoolishValueParser::new())]
    pub no_upgrade_check: bool,

    /// Suppress non-essential output
    // The conflict with `verbose` is declared on `verbose` only: a global
    // conflict reference breaks in nested subcommands that shadow
    // `verbose` locally (`fabro run` carries its own -v) — one
    // declaration keeps the pair exclusive at every level that has both.
    #[arg(long, global = true, env = EnvVars::FABRO_QUIET, value_parser = clap::builder::BoolishValueParser::new())]
    pub quiet: bool,

    /// Enable verbose output
    #[arg(long, global = true, env = EnvVars::FABRO_VERBOSE, value_parser = clap::builder::BoolishValueParser::new(), conflicts_with = "quiet")]
    pub verbose: bool,
}

pub(crate) fn global_args_cli_layer(globals: &GlobalArgs) -> CliLayer {
    let format = globals.json.then_some(OutputFormat::Json);
    let verbosity = match (globals.quiet, globals.verbose) {
        (true, _) => Some(OutputVerbosity::Quiet),
        (_, true) => Some(OutputVerbosity::Verbose),
        _ => None,
    };
    let output =
        (format.is_some() || verbosity.is_some()).then_some(CliOutputLayer { format, verbosity });
    let updates = globals
        .no_upgrade_check
        .then_some(CliUpdatesLayer { check: Some(false) });
    let logging = globals.debug.then_some(CliLoggingLayer {
        level: Some("debug".to_string()),
    });

    CliLayer {
        output,
        updates,
        logging,
        ..CliLayer::default()
    }
}

pub(crate) fn printer_from_verbosity(verbosity: OutputVerbosity) -> Printer {
    match verbosity {
        OutputVerbosity::Quiet => Printer::Quiet,
        OutputVerbosity::Normal => Printer::Default,
        OutputVerbosity::Verbose => Printer::Verbose,
    }
}

pub(crate) fn require_no_json_override(process_local_json: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !process_local_json,
        "--json is not supported for this command"
    );
    Ok(())
}

pub(crate) fn parse_duration(s: &str) -> Result<chrono::Duration> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration string");
    }
    let (num_str, unit) = s.split_at(s.len() - 1);
    let num: i64 = num_str
        .parse()
        .with_context(|| format!("invalid duration: {s}"))?;
    match unit {
        "h" => Ok(chrono::Duration::hours(num)),
        "d" => Ok(chrono::Duration::days(num)),
        _ => bail!("invalid duration unit '{unit}' in '{s}' (expected 'h' or 'd')"),
    }
}

pub(crate) fn default_web_url() -> String {
    format!("http://127.0.0.1:{DEFAULT_TCP_PORT}")
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct StorageDirArgs {
    /// Local storage directory (default: ~/.fabro/storage)
    #[arg(long, env = EnvVars::FABRO_STORAGE_DIR)]
    pub(crate) storage_dir: Option<PathBuf>,
}

impl StorageDirArgs {
    pub(crate) fn as_deref(&self) -> Option<&Path> {
        self.storage_dir.as_deref()
    }

    pub(crate) fn clone_path(&self) -> Option<PathBuf> {
        self.storage_dir.clone()
    }
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ServerTargetArgs {
    /// Fabro server target: http(s) URL or absolute Unix socket path
    #[arg(long = "server", env = EnvVars::FABRO_SERVER)]
    pub(crate) server: Option<String>,
}

impl ServerTargetArgs {
    pub(crate) fn as_deref(&self) -> Option<&str> {
        self.server.as_deref()
    }
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ServerConnectionArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct McpNamespace {
    #[command(subcommand)]
    pub(crate) command: McpCommand,
}

#[derive(Subcommand)]
pub(crate) enum McpCommand {
    /// Start the Fabro MCP server over stdio
    Start(McpStartArgs),
    /// Print MCP client configuration JSON
    Config(McpConfigArgs),
    /// Configure an MCP client to launch Fabro
    Init(McpInitArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct McpStartArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,
}

#[derive(Args, Debug, Clone)]
pub(crate) struct McpConfigArgs {
    /// Name of the mcpServers entry; use distinct names to register multiple
    /// Fabro servers
    #[arg(long, value_name = "NAME", default_value = fabro_mcp_server::SERVER_NAME, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub(crate) name: String,

    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,
}

#[derive(Args, Debug, Clone)]
pub(crate) struct McpInitArgs {
    pub(crate) agent: McpAgent,

    #[command(flatten)]
    pub(crate) config: McpConfigArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum McpAgent {
    Claude,
    Cursor,
    Windsurf,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct InputOverrideArgs {
    /// Override a workflow input value (repeatable, format: KEY=VALUE)
    #[arg(short = 'I', long = "input", value_name = "KEY=VALUE")]
    pub(crate) values: Vec<String>,
}

#[derive(Args)]
pub(crate) struct RunArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(flatten)]
    pub(crate) inputs: InputOverrideArgs,

    /// Workflow name, path, or OWNER/REPO[@REF]:WORKFLOW. Not required
    /// by clap: the orchestration verbs ride as subcommands
    /// (`fabro run mark`, ADR-0039), so the command path enforces the
    /// positional when no verb was given.
    #[allow(
        rustdoc::broken_intra_doc_links,
        reason = "the help text's `[@REF]` is an optional segment, not a link"
    )]
    pub(crate) workflow: Option<PathBuf>,

    /// Acquire workflow source locally from a GitHub OWNER/REPO using native
    /// Git credentials
    #[arg(long, requires = "workflow", value_name = "OWNER/REPO")]
    pub(crate) workflow_repo: Option<GitHubRepositorySlug>,

    /// Workflow branch, tag, HEAD (default), or full commit SHA; qualify
    /// ambiguous names
    #[arg(long, requires = "workflow_repo", value_name = "REF")]
    pub(crate) workflow_ref: Option<String>,

    /// Observe this target directory instead of cwd; Folder targets require
    /// server filesystem access
    #[arg(long, conflicts_with_all = ["target_repo", "target_repo_selector"], value_name = "PATH")]
    pub(crate) target_from: Option<PathBuf>,

    /// Target GitHub repository and optional working branch
    #[arg(long = "target", conflicts_with_all = ["target_repo", "target_branch"], value_name = "OWNER/REPO[@BRANCH]")]
    pub(crate) target_repo_selector: Option<String>,

    /// Target GitHub OWNER/REPO; the execution sandbox still needs its own
    /// clone credentials
    #[arg(long, value_name = "OWNER/REPO")]
    pub(crate) target_repo: Option<GitHubRepositorySlug>,

    /// Target working branch (default: remote default branch), pinned to its
    /// observed commit
    #[arg(long, requires = "target_repo", value_name = "BRANCH")]
    pub(crate) target_branch: Option<String>,

    /// Simulate execution; workflow source may still be fetched and uploaded
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Auto-approve all human gates
    #[arg(long)]
    pub(crate) auto_approve: bool,

    /// Fire although a required LLM provider has no stored credential or
    /// sits in a closed usage window; the readiness refusal becomes a
    /// warning (fabro-b46e, fabro-b869)
    #[arg(long)]
    pub(crate) force: bool,

    /// Override the workflow goal (available as {{ goal }} in prompts)
    #[arg(long)]
    pub(crate) goal: Option<String>,

    /// Read a per-run goal value from a local file
    #[arg(long, conflicts_with = "goal")]
    pub(crate) goal_file: Option<PathBuf>,

    /// Explicit run title (normalized by the server; at most 100
    /// characters). The default derives from the workflow name.
    /// ADR-0051: an expectation prefix must be set at create — the
    /// title is born right, never patched after the fact.
    #[arg(long)]
    pub(crate) title: Option<String>,

    /// Override default LLM model
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Override default LLM provider
    #[arg(long)]
    pub(crate) provider: Option<String>,

    /// Enable verbose output
    #[arg(short, long)]
    pub(crate) verbose: bool,

    /// Named environment for agent tools
    #[arg(long)]
    pub(crate) environment: Option<String>,

    /// Attach a label to this run (repeatable, format: KEY=VALUE)
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub(crate) label: Vec<String>,

    /// Link this run to an existing orchestration parent run
    #[arg(long, value_name = "RUN")]
    pub(crate) parent: Option<String>,

    /// Keep the sandbox alive after the run finishes (for debugging)
    #[arg(long)]
    pub(crate) preserve_sandbox: bool,

    /// Run the workflow in the background and print the run ID
    #[arg(short = 'd', long)]
    pub(crate) detach: bool,
}

#[derive(Args)]
pub(crate) struct PreflightArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(flatten)]
    pub(crate) inputs: InputOverrideArgs,

    /// Path to a .fabro workflow file or .toml task config
    pub(crate) workflow: PathBuf,

    /// Override the workflow goal (available as {{ goal }} in prompts)
    #[arg(long)]
    pub(crate) goal: Option<String>,

    /// Read the workflow goal from a file
    #[arg(long, conflicts_with = "goal")]
    pub(crate) goal_file: Option<PathBuf>,

    /// Override default LLM model
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Override default LLM provider
    #[arg(long)]
    pub(crate) provider: Option<String>,

    /// Enable verbose output
    #[arg(short, long)]
    pub(crate) verbose: bool,

    /// Named environment for agent tools
    #[arg(long)]
    pub(crate) environment: Option<String>,
}

#[derive(Args)]
pub(crate) struct RunFilterArgs {
    /// Only include runs started before this date (YYYY-MM-DD prefix match)
    #[arg(long)]
    pub(crate) before: Option<String>,

    /// Filter by workflow name (substring match)
    #[arg(long)]
    pub(crate) workflow: Option<String>,

    /// Filter by label (KEY=VALUE, repeatable, AND semantics)
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub(crate) label: Vec<String>,

    /// Include orphan directories (no matching durable run)
    #[arg(long)]
    pub(crate) orphans: bool,
}

#[derive(Args)]
pub(crate) struct RunsListArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    #[command(flatten)]
    pub(crate) filter: RunFilterArgs,

    /// Show all runs, not just running (like docker ps -a): active plus
    /// terminal runs, including archived ones. Archived rows are marked
    /// `archived/<status>` in the table and carry `"archived": true` in
    /// --json output. Use --archived for archived runs only.
    #[arg(short = 'a', long)]
    pub(crate) all: bool,

    /// Show only archived runs (terminal runs carrying the archived
    /// overlay flag). Mutually exclusive with -a: -a includes archived
    /// runs among everything else, --archived filters down to them.
    #[arg(long, conflicts_with = "all")]
    pub(crate) archived: bool,

    /// Only display run IDs
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,

    /// Only display runs linked to this orchestration parent
    #[arg(long, value_name = "RUN")]
    pub(crate) parent: Option<String>,

    /// Show at most N runs (newest first). The table stops paging the
    /// server once it holds N matching rows; --json and --quiet cap the
    /// same way
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=500))]
    pub(crate) limit: Option<u32>,

    /// Only show runs the delete door stands open on (ADR-0057): rows
    /// whose derived `deletable` is true. Filtered client-side over the
    /// fetched pages; a run without an evaluated indicator never counts.
    /// Combine with `runs inspect` to read the blocked reasons.
    #[arg(long)]
    pub(crate) deletable: bool,

    /// Print the table oldest first (the order before work#1413). The
    /// rows are still the newest N; --json and --quiet stay newest first
    #[arg(long)]
    pub(crate) oldest: bool,
}

#[derive(Args)]
pub(crate) struct RunsRemoveArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run IDs or workflow names to remove
    #[arg(required = true)]
    pub(crate) runs: Vec<String>,

    /// Accept a raw run ID without resolving it first. The server's delete
    /// door checks every deletion blocker regardless (ADR-0057): a blocked
    /// run is refused whatever this says.
    #[arg(short, long)]
    pub(crate) force: bool,
}

#[derive(Args)]
pub(crate) struct RunsArchiveArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run IDs or workflow names to archive
    #[arg(required = true)]
    pub(crate) runs: Vec<String>,
}

#[derive(Args)]
pub(crate) struct RunsUnarchiveArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run IDs or workflow names to unarchive
    #[arg(required = true)]
    pub(crate) runs: Vec<String>,
}

#[derive(Args)]
pub(crate) struct RunsApproveArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run IDs or workflow names to approve
    #[arg(required = true)]
    pub(crate) runs: Vec<String>,
}

#[derive(Args)]
pub(crate) struct RunsDenyArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Reason for denying execution
    #[arg(long)]
    pub(crate) reason: Option<String>,

    /// Run IDs or workflow names to deny
    #[arg(required = true)]
    pub(crate) runs: Vec<String>,
}

#[derive(Args)]
pub(crate) struct EventsArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name (most recent run)
    pub(crate) run:    String,
    /// Follow event output
    #[arg(short, long)]
    pub(crate) follow: bool,
    /// Events since timestamp or relative (e.g. "42m", "2h",
    /// "2026-01-02T13:00:00Z")
    #[arg(long)]
    pub(crate) since:  Option<String>,
    /// Lines from end (default: all)
    #[arg(short = 'n', long)]
    pub(crate) tail:   Option<usize>,
    /// Formatted colored output with rendered assistant text
    #[arg(short = 'p', long)]
    pub(crate) pretty: bool,
}

#[derive(Args)]
pub(crate) struct LogsArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name (most recent run)
    pub(crate) run:  String,
    /// Lines from end (default: all)
    #[arg(short = 'n', long)]
    pub(crate) tail: Option<usize>,
}

#[derive(Args)]
pub(crate) struct ValidateArgs {
    /// Path to the .fabro workflow file
    pub(crate) workflow: PathBuf,
}

#[derive(Debug, Clone, Copy, ValueEnum, strum::Display)]
pub(crate) enum GraphDirection {
    /// Left to right
    #[strum(to_string = "LR")]
    Lr,
    /// Top to bottom
    #[strum(to_string = "TB")]
    Tb,
}

#[derive(Debug, Clone, Copy, ValueEnum, strum::Display)]
pub(crate) enum GraphOutputFormat {
    #[strum(to_string = "svg")]
    Svg,
}

#[derive(Args)]
pub(crate) struct GraphArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    /// Path to the .fabro workflow file, .toml task config, or project workflow
    /// name
    pub(crate) workflow: PathBuf,

    /// Output format
    #[arg(long, value_enum, default_value_t = GraphOutputFormat::Svg)]
    pub(crate) format: GraphOutputFormat,

    /// Output file path (defaults to stdout)
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,

    /// Graph layout direction (overrides the DOT file's rankdir)
    #[arg(short = 'd', long)]
    pub(crate) direction: Option<GraphDirection>,

    /// Render even when workflow validation reports errors
    #[arg(long)]
    pub(crate) allow_invalid: bool,
}

#[derive(Args)]
pub(crate) struct ArtifactListArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID (or prefix)
    pub(crate) run_id: String,

    /// Filter to artifacts from a specific node
    #[arg(long)]
    pub(crate) node: Option<String>,

    /// Filter to artifacts from a specific stage visit (node@visit)
    #[arg(long)]
    pub(crate) stage: Option<String>,

    /// Filter to artifacts from a specific retry attempt
    #[arg(long)]
    pub(crate) retry: Option<u32>,
}

#[derive(Args)]
pub(crate) struct ArtifactCpArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Source: RUN_ID (all artifacts) or RUN_ID:path (specific artifact)
    pub(crate) source: String,

    /// Destination directory (defaults to current directory)
    #[arg(default_value = ".")]
    pub(crate) dest: PathBuf,

    /// Filter to artifacts from a specific node
    #[arg(long)]
    pub(crate) node: Option<String>,

    /// Filter to artifacts from a specific stage visit (node@visit)
    #[arg(long)]
    pub(crate) stage: Option<String>,

    /// Filter to artifacts from a specific retry attempt
    #[arg(long)]
    pub(crate) retry: Option<u32>,

    /// Preserve node[/visit_{N}]/retry_{N}/ directory structure
    #[arg(long)]
    pub(crate) tree: bool,
}

#[derive(Args)]
pub(crate) struct CpArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Source: `<run-id>:<path>` or local path
    pub(crate) src:       String,
    /// Destination: `<run-id>:<path>` or local path
    pub(crate) dst:       String,
    /// Recurse into directories
    #[arg(short, long)]
    pub(crate) recursive: bool,
}

#[derive(Args)]
pub(crate) struct PreviewArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run:    String,
    /// Port number
    pub(crate) port:   u16,
    /// Generate a signed URL (embeds auth token, no headers needed)
    #[arg(long)]
    pub(crate) signed: bool,
    /// Signed URL expiry in seconds (default 3600, requires --signed)
    #[arg(long, default_value = "3600", requires = "signed")]
    pub(crate) ttl:    i32,
    /// Open URL in browser (implies --signed)
    #[arg(long)]
    pub(crate) open:   bool,
}

#[derive(Args)]
pub(crate) struct SshArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run:   String,
    /// SSH access expiry in minutes (default 60)
    #[arg(long, default_value = "60")]
    pub(crate) ttl:   f64,
    /// Print the SSH command instead of connecting
    #[arg(long)]
    pub(crate) print: bool,
}

#[derive(Args)]
pub(crate) struct DiffArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run:  String,
    /// Show diff for a specific node
    #[arg(long)]
    pub(crate) node: Option<String>,
}

#[derive(Args)]
pub(crate) struct InspectArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name (most recent run)
    pub(crate) run: String,
}

#[derive(Args)]
pub(crate) struct DumpArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name
    pub(crate) run: String,

    /// Output directory (must not exist or be empty)
    #[arg(long, short)]
    pub(crate) output: PathBuf,
}

#[derive(Args)]
pub(crate) struct SnapshotArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name
    pub(crate) run: String,

    /// Output file for the git bundle (default:
    /// fabro-snapshot-<run>.bundle in the current directory)
    #[arg(long, short = 'o', visible_alias = "out")]
    pub(crate) output: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct SecretListArgs;

#[derive(Args)]
pub(crate) struct SecretRmArgs {
    /// Name of the secret to remove
    pub(crate) key: String,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum SecretTypeArg {
    Token,
    File,
}

#[derive(Args)]
pub(crate) struct SecretSetArgs {
    /// Name of the secret
    pub(crate) key:         String,
    /// Value to store (omit to enter interactively)
    pub(crate) value:       Option<String>,
    /// Read the secret value from stdin
    #[arg(long, conflicts_with = "value")]
    pub(crate) value_stdin: bool,
    /// Secret storage type
    #[arg(long, value_enum, default_value = "token")]
    pub(crate) r#type:      SecretTypeArg,
    /// Optional human-readable description
    #[arg(long)]
    pub(crate) description: Option<String>,
}

#[derive(Args)]
pub(crate) struct VariableListArgs;

#[derive(Args)]
pub(crate) struct VariableGetArgs {
    /// Name of the variable to get
    pub(crate) name: String,
}

#[derive(Args)]
pub(crate) struct VariableRmArgs {
    /// Name of the variable to remove
    pub(crate) name: String,
}

#[derive(Args)]
pub(crate) struct VariableSetArgs {
    /// Name of the variable
    pub(crate) name:        String,
    /// Value to store
    pub(crate) value:       Option<String>,
    /// Read the variable value from stdin
    #[arg(long, conflicts_with = "value")]
    pub(crate) value_stdin: bool,
    /// Optional human-readable description
    #[arg(long)]
    pub(crate) description: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ResumeArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or unambiguous prefix
    pub(crate) run: String,

    /// Run in the background and print the run ID
    #[arg(short = 'd', long)]
    pub(crate) detach: bool,
}

#[derive(Args)]
pub(crate) struct RetryArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID (or unambiguous prefix)
    pub(crate) run_id: String,

    /// Fire through a provider credential-readiness miss (the finding stays
    /// a warning)
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Args)]
pub(crate) struct ForkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID (or unambiguous prefix)
    pub(crate) run_id: String,

    /// Target checkpoint: node name, node@visit, or @ordinal (omit to fork from
    /// latest)
    pub(crate) target: Option<String>,

    /// Show the checkpoint timeline instead of forking
    #[arg(long)]
    pub(crate) list: bool,

    /// Fire through a provider credential-readiness miss (the finding stays
    /// a warning)
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Args)]
pub(crate) struct RewindArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID (or unambiguous prefix)
    pub(crate) run_id: String,

    /// Target checkpoint: node name, node@visit, or @ordinal (omit with --list)
    pub(crate) target: Option<String>,

    /// Show the checkpoint timeline instead of rewinding
    #[arg(long)]
    pub(crate) list: bool,

    /// Fire through a provider credential-readiness miss (the finding stays
    /// a warning)
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Args)]
pub(crate) struct TimelineArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID (or unambiguous prefix)
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct WaitArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name (most recent run)
    pub(crate) run: String,

    /// Maximum time to wait in seconds
    #[arg(long, value_name = "SECONDS")]
    pub(crate) timeout: Option<u64>,

    /// Poll interval in milliseconds
    #[arg(long, value_name = "MS", default_value = "1000")]
    pub(crate) interval: u64,
}

#[derive(Args)]
pub(crate) struct SteerArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix to steer
    pub(crate) run: String,

    /// Steer message text (omit when --text-stdin is used)
    pub(crate) text: Option<String>,

    /// Read steer text from stdin instead of a positional arg
    #[arg(long, conflicts_with = "text")]
    pub(crate) text_stdin: bool,

    /// Cancel the in-flight LLM stream / tool calls and deliver the message
    /// as the next user turn (default: append to the steering queue).
    #[arg(long)]
    pub(crate) interrupt: bool,

    /// Agent stage to steer, as its stage id (node@visit) or node name
    /// (default: the run's one live agent stage)
    #[arg(long, value_name = "STAGE")]
    pub(crate) stage: Option<String>,
}

#[derive(Args)]
pub(crate) struct AskArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name anchoring the session. Omitted, the
    /// newest live run anchors it — the run-less supervisor posture
    /// (work#1453; the storage-level session stays run-anchored per
    /// work#1468).
    pub(crate) run: Option<String>,

    /// Question to ask. Required unless --session names an existing
    /// conversation: that combination with --capability is the flip verb.
    #[arg(short = 'p', long = "prompt", required_unless_present = "session")]
    pub(crate) prompt: Option<String>,

    /// Optional model name
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Existing session id to continue — a UI-started conversation
    /// resumes here, and vice versa (the transcript is one)
    #[arg(long, value_name = "SESSION_ID")]
    pub(crate) session: Option<fabro_types::SessionId>,

    /// Capability tier for the session: `readonly` (the default posture)
    /// or `full` (the supervisor) — the server-enforced, audited flip the
    /// web UI performs (ADR-0046)
    #[arg(long, value_enum)]
    pub(crate) capability: Option<CapabilityArg>,
}

/// Ask Fabro capability tier, as `--capability` spells it (work#1453).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum CapabilityArg {
    /// The default posture: read-only registry tools only
    #[value(name = "readonly")]
    ReadOnly,
    /// The supervisor posture: registry tools execute cross-run
    #[value(name = "full")]
    Full,
}

impl From<CapabilityArg> for AskFabroCapability {
    fn from(value: CapabilityArg) -> Self {
        match value {
            CapabilityArg::ReadOnly => Self::ReadOnly,
            CapabilityArg::Full => Self::FullAccess,
        }
    }
}

#[derive(Args)]
pub(crate) struct WorkflowListArgs;

#[derive(Args)]
pub(crate) struct WorkflowCreateArgs {
    /// Name of the workflow
    pub(crate) name: String,

    /// Goal description for the workflow
    #[arg(short, long)]
    pub(crate) goal: Option<String>,
}

#[derive(Args)]
pub(crate) struct WorkflowShowArgs {
    /// The stored workflow version id (64 hex chars)
    pub(crate) id: String,

    /// Print one file's content instead of the bundle overview
    #[arg(short, long)]
    pub(crate) file: Option<String>,

    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct ProviderLoginArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    /// LLM provider to authenticate with
    #[arg(long)]
    pub(crate) provider: ProviderId,

    /// Read an API key from stdin instead of prompting
    #[arg(long)]
    pub(crate) api_key_stdin: bool,
}

#[derive(Args)]
pub(crate) struct SystemInfoArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,
}

/// One judgment call (ADR-0022): the request as written, where the log
/// line lands, and the provenance the log records.
#[derive(Args, Debug, Clone)]
pub(crate) struct JudgmentArgs {
    /// JSON file with {state, questions}; omit to read stdin
    #[arg(long, value_name = "PATH")]
    pub(crate) request: Option<PathBuf>,

    /// Wire model id; defaults to the engine's judgment model
    #[arg(long, value_name = "MODEL", default_value = fabro_llm::DEFAULT_MODEL)]
    pub(crate) model: String,

    /// Judgment endpoint (ops seam: proxies, scripted twins); defaults to the
    /// engine's endpoint
    #[arg(long, value_name = "URL", default_value = fabro_llm::DEFAULT_BASE_URL)]
    pub(crate) endpoint: String,

    /// Where the log line is appended; omit for the canonical session log,
    /// "-" to log nowhere
    #[arg(long, value_name = "PATH")]
    pub(crate) log_file: Option<String>,

    /// Provenance: the calling skill (integrate, iterate, ...)
    #[arg(long, default_value = "")]
    pub(crate) skill: String,

    /// Provenance: the phase inside the skill
    #[arg(long, default_value = "")]
    pub(crate) phase: String,

    /// Provenance: the judged object (commit sha, file, seed id)
    #[arg(long, default_value = "")]
    pub(crate) subject: String,

    /// Provenance: the run whose hook asks (switches to the run log shape)
    #[arg(long)]
    pub(crate) run_id: Option<String>,

    /// Provenance: the node that just completed (needs --run-id)
    #[arg(long, requires = "run_id")]
    pub(crate) node: Option<String>,

    /// Provenance: the visit number of that node in the run (needs --run-id)
    #[arg(long, requires = "run_id")]
    pub(crate) visit: Option<u32>,

    /// Outbound call budget in seconds
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    pub(crate) max_time: u64,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct VersionArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct RunsPruneArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,

    #[command(flatten)]
    pub(crate) filter: RunFilterArgs,

    /// Only prune runs older than this duration (e.g. 24h, 7d). Default: 24h
    /// when no explicit filters are set.
    #[arg(
        long,
        value_name = "DURATION",
        value_parser = parse_duration
    )]
    pub(crate) older_than: Option<chrono::Duration>,

    /// Actually delete (default is dry-run)
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Args)]
pub(crate) struct DfArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,

    /// Show per-run breakdown
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

#[derive(Args)]
pub(crate) struct StatsArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,
}

#[derive(Args)]
pub(crate) struct SystemEventsArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,

    /// Filter by run ID (repeatable)
    #[arg(long = "run-id")]
    pub(crate) run_ids: Vec<String>,
}

#[derive(Args)]
pub(crate) struct SystemRepairArgs {
    #[command(subcommand)]
    pub(crate) command: SystemRepairCommand,
}

#[derive(Subcommand)]
pub(crate) enum SystemRepairCommand {
    /// List runs that cannot be loaded from durable storage
    Runs(SystemRepairRunsArgs),
}

#[derive(Args)]
pub(crate) struct SystemRepairRunsArgs {
    #[command(flatten)]
    pub(crate) connection: ServerConnectionArgs,

    /// Preview deleting unreadable runs
    #[arg(long)]
    pub(crate) delete: bool,

    /// Actually delete unreadable runs (default is dry-run)
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Args)]
pub(crate) struct SettingsArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct PrCreateArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
    /// LLM model for generating PR description
    #[arg(long)]
    pub(crate) model:  Option<String>,
    /// Create PR even if the run status is not succeeded/partially_succeeded
    #[arg(short, long)]
    pub(crate) force:  bool,
}

#[derive(Args)]
pub(crate) struct PrViewArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct PrListArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The repository to list (`owner/name`)
    #[arg(long)]
    pub(crate) repo: String,

    /// Only pull requests carrying this label (for example merge:enabled)
    #[arg(long)]
    pub(crate) label: Option<String>,

    /// State filter: open, closed, or all
    #[arg(long, default_value = "open")]
    pub(crate) state: String,
}

#[derive(Args)]
pub(crate) struct PrMergeByIdArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The pull request's opaque provider-stable id
    pub(crate) id: String,

    /// The repository the pull request lives in (`owner/name`)
    #[arg(long)]
    pub(crate) repo: String,

    /// How the merge lands: merge, squash, or rebase
    #[arg(long, default_value = "merge")]
    pub(crate) method: String,
}

#[derive(Args)]
pub(crate) struct PrPushResolutionArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The SESSION pull request whose head branch receives the
    /// resolution: it must be open and carry the merge:enabled label,
    /// and the commit must sit on its head branch in the calling run's
    /// checkout (the door pushes only that branch, read off the pull
    /// request itself)
    pub(crate) id: String,

    /// The resolution commit's sha (short or full), as committed on the
    /// pull request's head branch in the calling run's checkout
    pub(crate) commit: String,

    /// The repository the pull request lives in (`owner/name`)
    #[arg(long)]
    pub(crate) repo: String,
}

#[derive(Args)]
pub(crate) struct PrLinkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
    /// GitHub pull request URL to associate with the run
    pub(crate) url:    String,
}

#[derive(Args)]
pub(crate) struct PrUnlinkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct ParentLinkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Child run selector
    pub(crate) child_run:  String,
    /// Parent run selector
    pub(crate) parent_run: String,
}

#[derive(Args)]
pub(crate) struct ParentUnlinkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Child run selector
    pub(crate) child_run: String,
}

#[derive(Args)]
pub(crate) struct PrMergeArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
    /// Merge method: merge, squash, or rebase
    #[arg(long, value_enum, default_value_t = MergeStrategy::Squash)]
    pub(crate) method: MergeStrategy,
}

#[derive(Args)]
pub(crate) struct PrCloseArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID or prefix
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct StartArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name
    pub(crate) run: String,
}

#[derive(Args)]
pub(crate) struct AttachArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Run ID prefix or workflow name
    pub(crate) run: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RunWorkerMode {
    Start,
    Resume,
}

#[derive(Args)]
pub(crate) struct RunWorkerArgs {
    /// Fabro server target: http(s) URL or absolute Unix socket path
    #[arg(long)]
    pub(crate) server: String,

    /// Fabro storage directory for loading worker-visible secrets
    #[arg(long, hide = true)]
    pub(crate) storage_dir: PathBuf,

    /// Run scratch directory
    #[arg(long)]
    pub(crate) run_dir: PathBuf,

    /// Run ID
    #[arg(long)]
    pub(crate) run_id: fabro_types::RunId,

    /// Worker mode
    #[arg(long, value_enum)]
    pub(crate) mode: RunWorkerMode,

    /// The Fabro home the server runs under, for the skills a Petri run's
    /// agents read
    #[arg(long, hide = true)]
    pub(crate) fabro_home: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ModelListArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    /// Filter by provider
    #[arg(short, long)]
    pub(crate) provider: Option<String>,

    /// Search for models matching this string
    #[arg(short, long)]
    pub(crate) query: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ModelTestArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    /// Filter by provider
    #[arg(short, long)]
    pub(crate) provider: Option<String>,

    /// Test a specific model
    #[arg(short, long)]
    pub(crate) model: Option<String>,

    /// Number of model tests to run concurrently in bulk mode
    #[arg(
        short = 'j',
        long,
        default_value_t = 4,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub(crate) jobs: usize,

    /// Run a multi-turn tool-use test
    #[arg(long, alias = "deep")]
    pub(crate) tools: bool,

    /// Request a reasoning-effort level (minimal, low, medium, high, xhigh,
    /// max)
    #[arg(long, value_parser = parse_reasoning_effort_arg)]
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Args)]
pub(crate) struct ExecArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    #[command(flatten)]
    pub(crate) agent: AgentArgs,
}

/// Agent tool permission level, as the `--permissions` flag spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum PermissionsArg {
    ReadOnly,
    ReadWrite,
    Full,
}

impl From<PermissionsArg> for PermissionLevel {
    fn from(value: PermissionsArg) -> Self {
        match value {
            PermissionsArg::ReadOnly => Self::ReadOnly,
            PermissionsArg::ReadWrite => Self::ReadWrite,
            PermissionsArg::Full => Self::Full,
        }
    }
}

/// Output format for `fabro exec`: human-readable assistant output on stdout
/// with progress on stderr, or one coding agent event per line as JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ExecOutputFormat {
    Text,
    Json,
}

/// Arguments for the agentic `fabro exec` session.
#[derive(Args)]
pub(crate) struct AgentArgs {
    /// Task prompt
    pub(crate) prompt: String,

    /// LLM provider (built-in or configured provider ID)
    #[arg(long)]
    pub(crate) provider: Option<String>,

    /// Model name (defaults per provider)
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Permission level for tool execution
    #[arg(long, value_enum)]
    pub(crate) permissions: Option<PermissionsArg>,

    /// Skip interactive prompts; deny tools outside permission level
    #[arg(long)]
    pub(crate) auto_approve: bool,

    /// Print LLM request/response debug info to stderr
    #[arg(long)]
    pub(crate) debug: bool,

    /// Print tool results, the transcript, and full LLM request/response JSON
    /// to stderr
    #[arg(long)]
    pub(crate) verbose: bool,

    /// Directory containing skill files (overrides default discovery)
    #[arg(long)]
    pub(crate) skills_dir: Option<String>,

    /// Output format (text for human-readable, json for NDJSON event stream)
    #[arg(long, value_enum)]
    pub(crate) output_format: Option<ExecOutputFormat>,
}

impl AgentArgs {
    /// Fill `None` fields from settings.toml values, then hardcoded defaults.
    pub(crate) fn apply_cli_defaults(
        &mut self,
        provider: Option<&str>,
        model: Option<&str>,
        permissions: Option<PermissionLevel>,
        output_format: Option<ExecOutputFormat>,
    ) {
        self.provider = self
            .provider
            .take()
            .or_else(|| provider.map(String::from))
            .or_else(|| Some("anthropic".to_string()));
        self.model = self.model.take().or_else(|| model.map(String::from));
        self.permissions = self
            .permissions
            .or_else(|| permissions.map(permissions_arg))
            .or(Some(PermissionsArg::ReadWrite));
        self.output_format = self
            .output_format
            .or(output_format)
            .or(Some(ExecOutputFormat::Text));
    }

    /// The permission level after defaults are applied.
    pub(crate) fn permission_level(&self) -> PermissionLevel {
        self.permissions
            .map_or(PermissionLevel::ReadWrite, PermissionLevel::from)
    }
}

fn permissions_arg(level: PermissionLevel) -> PermissionsArg {
    match level {
        PermissionLevel::ReadOnly => PermissionsArg::ReadOnly,
        PermissionLevel::ReadWrite => PermissionsArg::ReadWrite,
        PermissionLevel::Full => PermissionsArg::Full,
    }
}

#[derive(Args)]
pub(crate) struct UpgradeArgs {
    /// Target version (e.g. "0.5.0", "v0.5.0", or "v0.177.0-alpha.1")
    #[arg(long)]
    pub(crate) version: Option<String>,

    /// Include prereleases (alpha, beta, rc) when selecting the latest version
    #[arg(long, conflicts_with = "version")]
    pub(crate) prerelease: bool,

    /// Upgrade even if already on the target version
    #[arg(long)]
    pub(crate) force: bool,

    /// Preview what would happen without making changes
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Subcommand)]
pub(crate) enum RunCommands {
    // Boxed so `RunArgs` does not dominate the size of the flattened
    // `Commands` enum (clippy `large_enum_variant`).
    /// Register a workflow version, create a run, and start it
    Run(RunWithVerbs),
    /// Register a workflow version and create a submitted run
    Create(Box<RunArgs>),
    /// Start a created workflow run on the server
    Start(StartArgs),
    /// Attach to a running or finished workflow run
    Attach(AttachArgs),
    /// Internal: execute a single workflow run locally
    #[command(name = "__run-worker", hide = true)]
    RunWorker(RunWorkerArgs),
    /// Show the diff of changes from a workflow run
    #[command(hide = true)]
    Diff(DiffArgs),
    /// View the event log of a workflow run
    Events(EventsArgs),
    /// View the raw worker tracing log of a workflow run
    Logs(LogsArgs),
    /// Resume an interrupted workflow run
    Resume(ResumeArgs),
    /// Retry a finished workflow run from its last checkpoint in a new run
    Retry(RetryArgs),
    /// Fork a workflow run from an earlier checkpoint into a new run
    Fork(ForkArgs),
    /// Rewind a workflow run to an earlier checkpoint, replacing it
    Rewind(RewindArgs),
    /// Show the checkpoint timeline of a workflow run
    Timeline(TimelineArgs),
    /// Block until a workflow run completes
    Wait(WaitArgs),
    /// Steer a running agent mid-execution
    Steer(SteerArgs),
    /// Ask Fabro a read-only question about a run
    Ask(AskArgs),
}

/// `fabro run` carries the orchestration verbs as OPTIONAL subcommands
/// beside its workflow positional (ADR-0039 stage D, the grilled
/// `fabro run mark` / `fabro run queue` shape): `fabro run <workflow>`
/// starts a workflow exactly as before; `fabro run mark …` writes a
/// verdict. A workflow named exactly `mark` or `queue` would be
/// unreachable from the CLI — no line workflow carries those names.
#[derive(Args)]
pub(crate) struct RunWithVerbs {
    #[command(flatten)]
    pub(crate) run:  Box<RunArgs>,
    #[command(subcommand)]
    pub(crate) verb: Option<RunVerb>,
}

#[derive(Subcommand)]
pub(crate) enum RunVerb {
    /// Mark one orchestration field of another run (ADR-0039 stage D)
    Mark(RunMarkArgs),
    /// List the orchestration queue: terminal runs without a verdict on
    /// the field (ADR-0039 stage D)
    Queue(RunQueueArgs),
    /// Merge a merge-enabled run's pull request server-side (ADR-0039
    /// stage E — the merger's write door)
    Merge(RunMergeArgs),
    /// Resolve another run's resumable park to its recorded terminal
    /// verdict (denkhaus/work#2081 — the run-resolve door)
    Resolve(RunResolveArgs),
    /// Push a conflict resolution onto a merge-enabled run's own branch
    /// (ADR-0047 — the merger's resolve push door)
    PushResolution(RunPushResolutionArgs),
    /// Set a run's title — the CLI twin of the fabro_run_set_title
    /// agent tool (fabro-9711/ADR-0030); defaults to THIS run through
    /// the engine-bound FABRO_RUN_ID
    SetTitle(RunSetTitleArgs),
}

impl RunCommands {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Run(args) => match &args.verb {
                Some(RunVerb::Mark(_)) => "run mark",
                Some(RunVerb::Queue(_)) => "run queue",
                Some(RunVerb::Merge(_)) => "run merge",
                Some(RunVerb::Resolve(_)) => "run resolve",
                Some(RunVerb::PushResolution(_)) => "run push-resolution",
                Some(RunVerb::SetTitle(_)) => "run set-title",
                None => "run",
            },
            Self::Create(_) => "create",
            Self::Start(_) => "start",
            Self::Attach(_) => "attach",
            Self::RunWorker(_) => "__run-worker",
            Self::Diff(_) => "diff",
            Self::Events(_) => "events",
            Self::Logs(_) => "logs",
            Self::Resume(_) => "resume",
            Self::Retry(_) => "retry",
            Self::Fork(_) => "fork",
            Self::Rewind(_) => "rewind",
            Self::Timeline(_) => "timeline",
            Self::Steer(_) => "steer",
            Self::Ask(_) => "ask",
            Self::Wait(_) => "wait",
        }
    }
}

#[derive(Args)]
pub(crate) struct RunMarkArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The TARGET run the verdict applies to: always explicit — the
    /// adjudicator and the merger write verdicts about OTHER runs; a
    /// run marking itself is refused by the door
    pub(crate) run_id: String,

    /// The field and verdict as `<field>=<verdict>`: merge or closable,
    /// and enabled, refused, or parked; `merge=verified` settles a run
    /// whose park the adjudicator verified (its claim holds until the
    /// close)
    pub(crate) field_verdict: String,
}

#[derive(Args)]
pub(crate) struct RunMergeArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The TARGET run whose pull request merges: the run must carry a
    /// pull request the adjudicator marked merge:enabled — the merger
    /// integrates, it never judges content
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct RunResolveArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The TARGET run whose resumable park resolves: a
    /// blocked(parked)/blocked(soft_stop)/blocked(quota_rate_limit) run
    /// whose worker concluded — the door settles the terminal verdict the
    /// run's own conclusion recorded, never invents one
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct RunPushResolutionArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The TARGET run whose own branch receives the resolution: the run
    /// must carry a pull request the adjudicator marked merge:enabled —
    /// the door pushes only fabro/run/<id> for this run, and the commit
    /// must sit on that branch in the calling merger run's checkout
    pub(crate) run_id: String,

    /// The resolution commit's sha (short or full), as committed on the
    /// run branch in the calling merger run's checkout
    pub(crate) commit: String,
}

#[derive(Args)]
pub(crate) struct RunSetTitleArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// The TARGET run to retitle; omit it to title THIS run — the
    /// engine binds FABRO_RUN_ID for every command script, exactly like
    /// the agent tool's own-run default
    #[arg(long)]
    pub(crate) run: Option<String>,

    /// The new title: what THIS run works on — for a claimed work item,
    /// what that item demands (not a generic workflow label). The
    /// server trims, rejects blank, and rejects over 100 characters
    pub(crate) title: String,
}

#[derive(Args)]
pub(crate) struct RunQueueArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Which orchestration field the queue filters on: merge (the
    /// adjudicator's pass-one queue, default) or closable (the merger's)
    #[arg(long, default_value = "merge")]
    pub(crate) field: String,

    /// List exactly the runs settled on this verdict instead of the
    /// unsettled anti-join: enabled, refused, or verified. `--field closable
    /// --verdict enabled` is the closing pass's worklist (stage E);
    /// `--field merge --verdict verified` its verified-close worklist
    #[arg(long)]
    pub(crate) verdict: Option<String>,

    /// Restrict the anti-join to runs whose latest verdict on the NAMED
    /// OTHER field IS this verdict: <field>=<verdict>, for example
    /// merge=enabled. `--field closable --requires merge=enabled` is the
    /// merger's worklist (merge-enabled runs the merger has not settled
    /// a closable verdict on). Cannot combine with --verdict
    #[arg(long)]
    pub(crate) requires: Option<String>,

    /// Narrow the queue to one workflow's runs (the workflow slug, for
    /// example develop) — the adjudicator's worklist filter; absent
    /// means every workflow's terminal runs queue
    #[arg(long)]
    pub(crate) workflow: Option<String>,
}

#[derive(Subcommand)]
pub(crate) enum SandboxCommand {
    /// Copy files to/from a run's sandbox
    Cp(CpArgs),
    /// Get a preview URL for a port on a run's sandbox
    Preview(PreviewArgs),
    /// SSH into a run's sandbox
    Ssh(SshArgs),
}

impl SandboxCommand {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Cp(_) => "sandbox cp",
            Self::Preview(_) => "sandbox preview",
            Self::Ssh(_) => "sandbox ssh",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum RunsCommands {
    /// List workflow runs
    #[command(hide = true)]
    Ps(RunsListArgs),
    /// Remove one or more workflow runs
    Rm(RunsRemoveArgs),
    /// Show detailed information about a workflow run
    Inspect(InspectArgs),
    /// Approve a pending run for execution.
    Approve(RunsApproveArgs),
    /// Deny execution of a pending run.
    Deny(RunsDenyArgs),
    /// Mark terminal runs as archived (reviewed, no further action needed).
    /// Archived runs are hidden from default listings.
    Archive(RunsArchiveArgs),
    /// Restore archived runs to their prior terminal status.
    Unarchive(RunsUnarchiveArgs),
}

impl RunsCommands {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Ps(_) => "ps",
            Self::Rm(_) => "rm",
            Self::Inspect(_) => "inspect",
            Self::Approve(_) => "approve",
            Self::Deny(_) => "deny",
            Self::Archive(_) => "archive",
            Self::Unarchive(_) => "unarchive",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum ModelsCommand {
    /// List available models
    List(ModelListArgs),

    /// Test model availability by sending a simple prompt
    Test(ModelTestArgs),
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Run an agentic coding session
    #[command(hide = true)]
    Exec(ExecArgs),
    #[command(flatten)]
    RunCmd(RunCommands),
    /// Validate run configuration without executing
    Preflight(PreflightArgs),
    /// Validate a workflow
    Validate(ValidateArgs),
    /// Render a workflow graph as SVG
    Graph(GraphArgs),
    /// Inspect and copy run artifacts (screenshots, reports, traces)
    Artifact(ArtifactNamespace),
    /// Export a run's durable state to a directory
    Dump(DumpArgs),
    /// Export a run's snapshot repository as a git bundle
    Snapshot(SnapshotArgs),
    #[command(flatten)]
    RunsCmd(RunsCommands),
    /// List and test LLM models
    Model {
        #[command(subcommand)]
        command: Option<ModelsCommand>,
    },
    /// Ask the judgment model over a request (advisory, fail-open)
    Judgment(JudgmentArgs),
    /// Model Context Protocol server
    Mcp(McpNamespace),
    /// Server operations
    Server(ServerNamespace),
    /// Check environment and integration health
    Doctor(DoctorArgs),
    /// Show client and server version information
    Version(VersionArgs),
    /// Set up the Fabro environment (LLMs, certs, GitHub)
    Install {
        #[command(flatten)]
        args:    InstallArgs,
        #[command(subcommand)]
        command: Option<InstallCommand>,
    },
    /// Uninstall Fabro from this machine
    Uninstall(UninstallArgs),
    /// Manage CLI authentication state
    Auth(AuthNamespace),
    /// Pull request operations
    Pr(PrNamespace),
    /// Manage run parent links
    Parent(ParentNamespace),
    /// Manage server-owned secrets
    Secret(SecretNamespace),
    /// Operate on the repository's seeds issue tracker (.seeds/, sd-compatible)
    Seeds(SeedsNamespace),
    /// Manage server environments
    Env(EnvNamespace),
    /// Manage server automations (alias: auto)
    #[command(alias = "auto")]
    Automations(AutomationsNamespace),
    /// Manage the server's work-project registry
    Projects(ProjectsNamespace),
    /// Read and write work items and read their claims (ADR-0032)
    Work(WorkNamespace),
    /// Record stage observations (the script-stage door, ADR-0038)
    Observation(ObservationNamespace),
    /// Manage server-owned variables
    Variable(VariableNamespace),
    /// Authenticated read-only access to the server API (ADR-0019: GET only)
    Api(ApiNamespace),
    /// Inspect effective settings
    Settings(SettingsArgs),
    /// Workflow operations
    Workflow(WorkflowNamespace),
    /// Open the Discord community in the browser
    Discord,
    /// Open the docs website in the browser
    Docs,
    /// Upgrade fabro to the latest version
    Upgrade(UpgradeArgs),
    /// Repository commands
    Repo(RepoNamespace),
    /// Provider operations
    Provider(ProviderNamespace),
    /// Sandbox operations (cp, ssh, preview)
    Sandbox {
        #[command(subcommand)]
        command: SandboxCommand,
    },
    /// Generate shell completions
    Completion(CompletionArgs),
    /// System maintenance commands
    System(SystemNamespace),
    /// Send a queued analytics event (internal)
    #[command(name = "__send_analytics", hide = true)]
    SendAnalytics {
        /// Path to the JSON event file
        path: PathBuf,
    },
    /// Send a queued panic event to Sentry (internal)
    #[command(name = "__send_panic", hide = true)]
    SendPanic {
        /// Path to the JSON event file
        path: PathBuf,
    },
    /// Print generated CLI reference Markdown (internal)
    #[command(name = "__cli-reference", hide = true)]
    CliReference,
    /// Render a DOT graph to SVG (internal)
    #[command(name = "__render-graph", hide = true)]
    RenderGraph,
    /// Build a panic event and write JSON to stdout (internal testing)
    #[cfg(debug_assertions)]
    #[command(name = "__test_panic", hide = true)]
    TestPanic {
        /// Panic message
        message: String,
    },
}

impl Commands {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Artifact(ns) => match &ns.command {
                ArtifactCommand::List(_) => "artifact list",
                ArtifactCommand::Cp(_) => "artifact cp",
            },
            Self::Dump(_) => "dump",
            Self::Snapshot(_) => "snapshot",
            Self::Exec(_) => "exec",
            Self::RunCmd(cmd) => cmd.name(),
            Self::Preflight(_) => "preflight",
            Self::Validate(_) => "validate",
            Self::Graph(_) => "graph",
            Self::RunsCmd(cmd) => cmd.name(),
            Self::Judgment(_) => "judgment",
            Self::Model { command } => match command {
                Some(ModelsCommand::List(_)) => "model list",
                Some(ModelsCommand::Test(_)) => "model test",
                None => "model",
            },
            Self::Mcp(ns) => match &ns.command {
                McpCommand::Start(_) => "mcp start",
                McpCommand::Config(_) => "mcp config",
                McpCommand::Init(_) => "mcp init",
            },
            Self::Server(ns) => match &ns.command {
                ServerCommand::Start(_) => "server start",
                ServerCommand::Stop(_) => "server stop",
                ServerCommand::Restart(_) => "server restart",
                ServerCommand::Status(_) => "server status",
                ServerCommand::Serve(_) => "server __serve",
            },
            Self::Doctor(_) => "doctor",
            Self::Version(_) => "version",
            Self::Repo(ns) => match &ns.command {
                RepoCommand::Init(_) => "repo init",
                RepoCommand::Deinit => "repo deinit",
            },
            Self::Install { command, .. } => match command {
                None => "install",
                Some(InstallCommand::Github(_)) => "install github",
            },
            Self::Uninstall(_) => "uninstall",
            Self::Auth(ns) => match &ns.command {
                AuthCommand::Login(_) => "auth login",
                AuthCommand::Logout(_) => "auth logout",
                AuthCommand::Status(_) => "auth status",
            },
            Self::Pr(ns) => match &ns.command {
                PrCommand::Create(_) => "pr create",
                PrCommand::Link(_) => "pr link",
                PrCommand::Unlink(_) => "pr unlink",
                PrCommand::View(_) => "pr view",
                PrCommand::Merge(_) => "pr merge",
                PrCommand::Close(_) => "pr close",
                PrCommand::List(_) => "pr list",
                PrCommand::MergeById(_) => "pr merge-by-id",
                PrCommand::PushResolution(_) => "pr push-resolution",
            },
            Self::Parent(ns) => match &ns.command {
                ParentCommand::Link(_) => "parent link",
                ParentCommand::Unlink(_) => "parent unlink",
            },
            Self::Secret(ns) => match &ns.command {
                SecretCommand::List(_) => "secret list",
                SecretCommand::Rm(_) => "secret rm",
                SecretCommand::Set(_) => "secret set",
            },
            Self::Env(ns) => match &ns.command {
                EnvCommand::List(_) => "env list",
                EnvCommand::Show(_) => "env show",
                EnvCommand::Update(_) => "env update",
            },
            Self::Projects(ns) => match &ns.command {
                ProjectsCommand::Upsert(_) => "projects upsert",
            },
            Self::Work(ns) => match &ns.command {
                WorkCommand::List(_) => "work list",
                WorkCommand::Show(_) => "work show",
                WorkCommand::Create(_) => "work create",
                WorkCommand::Close(_) => "work close",
                WorkCommand::Update(_) => "work update",
                WorkCommand::Lane(_) => "work lane",
                WorkCommand::Priority(_) => "work priority",
                WorkCommand::Lock(_) => "work lock",
                WorkCommand::Unlock(_) => "work unlock",
                WorkCommand::Block(_) => "work block",
                WorkCommand::Unblock(_) => "work unblock",
                WorkCommand::Release(_) => "work release",
                WorkCommand::Link(_) => "work link",
                WorkCommand::Unlink(_) => "work unlink",
                WorkCommand::Radius(_) => "work radius",
                WorkCommand::Comments(_) => "work comments",
                WorkCommand::Claims(_) => "work claims",
                WorkCommand::Refresh(_) => "work refresh",
                WorkCommand::Project(ns) => match &ns.command {
                    WorkProjectCommand::Delete(_) => "work project delete",
                },
            },
            Self::Observation(ns) => match &ns.command {
                ObservationCommand::Record(_) => "observation record",
                ObservationCommand::List(_) => "observation list",
                ObservationCommand::Feed(_) => "observation feed",
                ObservationCommand::Manage(_) => "observation manage",
            },
            Self::Automations(ns) => match &ns.command {
                AutomationsCommand::List(_) => "automations list",
                AutomationsCommand::Show(_) => "automations show",
                AutomationsCommand::Runs(_) => "automations runs",
                AutomationsCommand::SetSchedule(_) => "automations set-schedule",
                AutomationsCommand::Pause(_) => "automations pause",
                AutomationsCommand::Unpause(_) => "automations unpause",
                AutomationsCommand::Breaker(ns) => match &ns.command {
                    AutomationsBreakerCommand::Reset(_) => "automations breaker reset",
                },
                AutomationsCommand::Fire(_) => "automations fire",
                AutomationsCommand::Status(_) => "automations status",
                AutomationsCommand::Delete(_) => "automations delete",
            },
            Self::Variable(ns) => match &ns.command {
                VariableCommand::List(_) => "variable list",
                VariableCommand::Get(_) => "variable get",
                VariableCommand::Rm(_) => "variable rm",
                VariableCommand::Set(_) => "variable set",
            },
            Self::Api(ns) => (&ns.command).into(),
            Self::Settings(_) => "settings",
            Self::Workflow(ns) => match &ns.command {
                WorkflowCommand::List(_) => "workflow list",
                WorkflowCommand::Create(_) => "workflow create",
                WorkflowCommand::Show(_) => "workflow show",
            },
            Self::Discord => "discord",
            Self::Docs => "docs",
            Self::Upgrade(_) => "upgrade",
            Self::Provider(ns) => match &ns.command {
                ProviderCommand::Login(_) => "provider login",
            },
            Self::Sandbox { command } => command.name(),
            Self::Completion(_) => "completion",
            Self::System(ns) => match &ns.command {
                SystemCommand::Info(_) => "system info",
                SystemCommand::Prune(_) => "system prune",
                SystemCommand::Df(_) => "system df",
                SystemCommand::Stats(_) => "system stats",
                SystemCommand::Events(_) => "system events",
                SystemCommand::Repair(args) => match &args.command {
                    SystemRepairCommand::Runs(_) => "system repair runs",
                },
            },
            Self::Seeds(ns) => match &ns.command {
                SeedsCommand::Create(_) => "seeds create",
                SeedsCommand::Show(_) => "seeds show",
                SeedsCommand::List(_) => "seeds list",
                SeedsCommand::Ready(_) => "seeds ready",
                SeedsCommand::Update(_) => "seeds update",
                SeedsCommand::Close(_) => "seeds close",
                SeedsCommand::Dep(_) => "seeds dep",
                SeedsCommand::Prime(_) => "seeds prime",
                SeedsCommand::Search(_) => "seeds search",
            },
            Self::SendAnalytics { .. } => "__send_analytics",
            Self::SendPanic { .. } => "__send_panic",
            Self::CliReference => "__cli-reference",
            Self::RenderGraph => "__render-graph",
            #[cfg(debug_assertions)]
            Self::TestPanic { .. } => "__test_panic",
        }
    }
}

#[derive(Args)]
pub(crate) struct PrNamespace {
    #[command(subcommand)]
    pub(crate) command: PrCommand,
}

#[derive(Subcommand)]
pub(crate) enum PrCommand {
    /// Create a pull request from a completed run
    Create(PrCreateArgs),
    /// Link or replace the GitHub pull request associated with a run
    Link(PrLinkArgs),
    /// Unlink the pull request associated with a run
    Unlink(PrUnlinkArgs),
    /// View pull request details
    View(PrViewArgs),
    /// Merge a pull request
    Merge(PrMergeArgs),
    /// Close a pull request
    Close(PrCloseArgs),
    /// List a repository's pull requests (the label door, ADR-0040)
    List(PrListArgs),
    /// Merge a repository pull request by its provider-stable id
    MergeById(PrMergeByIdArgs),
    /// Push a conflict resolution onto a session pull request's head branch
    /// (denkhaus/work#1869 — the merger's session resolve push door)
    PushResolution(PrPushResolutionArgs),
}

#[derive(Args)]
pub(crate) struct ParentNamespace {
    #[command(subcommand)]
    pub(crate) command: ParentCommand,
}

#[derive(Subcommand)]
pub(crate) enum ParentCommand {
    /// Link or replace a run's orchestration parent
    Link(ParentLinkArgs),
    /// Unlink a run from its orchestration parent
    Unlink(ParentUnlinkArgs),
}

#[derive(Args)]
pub(crate) struct ArtifactNamespace {
    #[command(subcommand)]
    pub(crate) command: ArtifactCommand,
}

#[derive(Subcommand)]
pub(crate) enum ArtifactCommand {
    /// List artifacts for a workflow run
    #[command(alias = "ls")]
    List(ArtifactListArgs),
    /// Copy artifacts from a workflow run
    Cp(ArtifactCpArgs),
}

#[derive(Args)]
pub(crate) struct SeedsNamespace {
    #[command(subcommand)]
    pub(crate) command: SeedsCommand,
}

/// sd-parity surface over the native seeds tracker (fabro-088b): each
/// subcommand maps 1:1 onto a `seeds::commands` typed input; flag names
/// mirror the reference CLI, raw values pass through unparsed (the
/// library owns validation and envelope shapes).
#[derive(Subcommand)]
pub(crate) enum SeedsCommand {
    /// Create a new seed
    Create(SeedsCreateArgs),
    /// Show one or more seeds by id
    Show(SeedsShowArgs),
    /// List seeds
    List(SeedsQueryArgs),
    /// List seeds with resolved dependencies
    Ready(SeedsQueryArgs),
    /// Update seed fields
    Update(SeedsUpdateArgs),
    /// Close one or more seeds
    Close(SeedsCloseArgs),
    /// Manage seed dependencies
    Dep(SeedsDepNamespace),
    /// Print a priming prompt from open seeds
    Prime(SeedsPrimeArgs),
    /// Search seeds by keyword
    Search(SeedsSearchArgs),
}

#[derive(Args)]
pub(crate) struct SeedsCreateArgs {
    /// Seed title
    #[arg(long)]
    pub(crate) title:       Option<String>,
    /// Seed type (task|bug|feature|epic)
    #[arg(long = "type")]
    pub(crate) kind:        Option<String>,
    /// Priority (0-4 or P0-P4)
    #[arg(long)]
    pub(crate) priority:    Option<String>,
    /// Full description body
    #[arg(long)]
    pub(crate) description: Option<String>,
    /// Comma-separated labels
    #[arg(long)]
    pub(crate) labels:      Option<String>,
    /// Assignee
    #[arg(long)]
    pub(crate) assignee:    Option<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:        bool,
}

#[derive(Args)]
pub(crate) struct SeedsShowArgs {
    /// Seed ids (prefixes allowed by the reference)
    pub(crate) ids:    Vec<String>,
    /// Output format (text|json)
    #[arg(long)]
    pub(crate) format: Option<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:   bool,
}

/// Shared filters for list/ready/search (mirrors the reference flags).
#[derive(Args)]
pub(crate) struct SeedsQueryArgs {
    /// Filter by status
    #[arg(long)]
    pub(crate) status:           Option<String>,
    /// Filter by type
    #[arg(long = "type")]
    pub(crate) kind:             Option<String>,
    /// Filter by assignee
    #[arg(long)]
    pub(crate) assignee:         Option<String>,
    /// Include all seeds (ignore defaults)
    #[arg(long)]
    pub(crate) all:              bool,
    /// Comma-separated labels (AND)
    #[arg(long)]
    pub(crate) label:            Option<String>,
    /// Comma-separated labels (OR)
    #[arg(long)]
    pub(crate) label_any:        Option<String>,
    /// Only unlabeled seeds
    #[arg(long)]
    pub(crate) unlabeled:        bool,
    /// Comma-separated priorities
    #[arg(long)]
    pub(crate) priority:         Option<String>,
    /// Upper priority bound
    #[arg(long)]
    pub(crate) priority_max:     Option<String>,
    /// Result limit
    #[arg(long)]
    pub(crate) limit:            Option<String>,
    /// Sort order
    #[arg(long)]
    pub(crate) sort:             Option<String>,
    /// Output format (text|json)
    #[arg(long)]
    pub(crate) format:           Option<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:             bool,
    /// Respect schedule windows (ready only)
    #[arg(long)]
    pub(crate) respect_schedule: bool,
}

#[derive(Args)]
pub(crate) struct SeedsSearchArgs {
    /// Search needle
    pub(crate) needle:  String,
    /// Shared list filters
    #[command(flatten)]
    pub(crate) filters: SeedsQueryArgs,
}

#[derive(Args)]
pub(crate) struct SeedsUpdateArgs {
    /// Seed id
    #[arg(long)]
    pub(crate) id:               Option<String>,
    /// New status (open|in_progress|closed)
    #[arg(long)]
    pub(crate) status:           Option<String>,
    /// New title
    #[arg(long)]
    pub(crate) title:            Option<String>,
    /// New assignee
    #[arg(long)]
    pub(crate) assignee:         Option<String>,
    /// New description body (replaces the whole body)
    #[arg(long)]
    pub(crate) description:      Option<String>,
    /// New type
    #[arg(long = "type")]
    pub(crate) kind:             Option<String>,
    /// New priority
    #[arg(long)]
    pub(crate) priority:         Option<String>,
    /// Labels to add (comma-separated)
    #[arg(long = "add-label")]
    pub(crate) add_label:        Option<String>,
    /// Labels to remove (comma-separated)
    #[arg(long = "remove-label")]
    pub(crate) remove_label:     Option<String>,
    /// Replace the whole label set
    #[arg(long = "set-labels")]
    pub(crate) set_labels:       Option<String>,
    /// Shallow-merge JSON into extensions
    #[arg(long)]
    pub(crate) extensions:       Option<String>,
    /// Remove the extensions field
    #[arg(long = "clear-extensions")]
    pub(crate) clear_extensions: bool,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:             bool,
}

#[derive(Args)]
pub(crate) struct SeedsCloseArgs {
    /// Seed ids
    pub(crate) ids:    Vec<String>,
    /// Closure reason (appended to the body)
    #[arg(long)]
    pub(crate) reason: Option<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:   bool,
}

#[derive(Args)]
pub(crate) struct SeedsDepNamespace {
    #[command(subcommand)]
    pub(crate) command: SeedsDepCommand,
}

#[derive(Subcommand)]
pub(crate) enum SeedsDepCommand {
    /// Add blocker ids to a seed
    Add(SeedsDepAddArgs),
    /// Remove a blocker id from seeds
    Remove(SeedsDepRemoveArgs),
    /// List dependency links
    List(SeedsDepListArgs),
}

#[derive(Args)]
pub(crate) struct SeedsDepAddArgs {
    /// Seed id followed by blocker ids
    pub(crate) ids:  Vec<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args)]
pub(crate) struct SeedsDepRemoveArgs {
    /// Seed ids followed by the blocker id
    pub(crate) ids:  Vec<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args)]
pub(crate) struct SeedsDepListArgs {
    /// Restrict to one seed id
    #[arg(long)]
    pub(crate) id:   Option<String>,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args)]
pub(crate) struct SeedsPrimeArgs {
    /// Compact template and section set
    #[arg(long)]
    pub(crate) compact: bool,
    /// JSON envelope output
    #[arg(long)]
    pub(crate) json:    bool,
}

#[derive(Args)]
pub(crate) struct SecretNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: SecretCommand,
}

#[derive(Subcommand)]
pub(crate) enum SecretCommand {
    /// List secret names
    #[command(alias = "ls")]
    List(SecretListArgs),
    /// Remove a secret
    Rm(SecretRmArgs),
    /// Set a secret value
    Set(SecretSetArgs),
}

#[derive(Args)]
pub(crate) struct EnvNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: EnvCommand,
}

#[derive(Subcommand)]
pub(crate) enum EnvCommand {
    /// List server environments
    #[command(alias = "ls")]
    List(EnvListArgs),
    /// Show one server environment
    Show(EnvShowArgs),
    /// Update a server environment
    Update(EnvUpdateArgs),
}

#[derive(Args)]
pub(crate) struct EnvListArgs;

#[derive(Args)]
pub(crate) struct EnvShowArgs {
    /// Environment id
    pub(crate) id: String,
}

#[derive(Args)]
pub(crate) struct EnvUpdateArgs {
    /// Environment id
    pub(crate) id: String,

    /// Docker image reference for the environment
    #[arg(long)]
    pub(crate) image: Option<String>,

    /// CPU count (provider-dependent)
    #[arg(long)]
    pub(crate) cpu: Option<i32>,

    /// Memory size (e.g. 4g)
    #[arg(long)]
    pub(crate) memory: Option<String>,

    /// Disk size (e.g. 20g)
    #[arg(long)]
    pub(crate) disk: Option<String>,

    /// Preserve sandbox instances after runs
    #[arg(long, conflicts_with = "no_preserve")]
    pub(crate) preserve: bool,

    /// Do not preserve sandbox instances after runs
    #[arg(long = "no-preserve")]
    pub(crate) no_preserve: bool,

    /// Stop sandboxes when a run reaches a terminal state
    #[arg(long, conflicts_with = "no_stop_on_terminal")]
    pub(crate) stop_on_terminal: bool,

    /// Do not stop sandboxes on terminal run states
    #[arg(long = "no-stop-on-terminal")]
    pub(crate) no_stop_on_terminal: bool,

    /// Auto-stop idle sandboxes after this duration (e.g. 30m)
    #[arg(long, conflicts_with = "no_auto_stop")]
    pub(crate) auto_stop: Option<String>,

    /// Clear the auto-stop idle duration
    #[arg(long = "no-auto-stop")]
    pub(crate) no_auto_stop: bool,
}

#[derive(Args)]
pub(crate) struct AutomationsNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: AutomationsCommand,
}

#[derive(Subcommand)]
pub(crate) enum AutomationsCommand {
    /// List server automations
    #[command(alias = "ls")]
    List(AutomationsListArgs),
    /// Show one server automation
    Show(AutomationsShowArgs),
    /// List the runs an automation created
    Runs(AutomationsRunsArgs),
    /// Change an automation's cron schedule
    SetSchedule(AutomationsSetScheduleArgs),
    /// Pause an automation's schedule trigger
    Pause(AutomationsPauseArgs),
    /// Re-enable an automation's schedule trigger
    Unpause(AutomationsPauseArgs),
    /// Circuit-breaker control
    Breaker(AutomationsBreakerNamespace),
    /// Fire an automation through its API trigger
    Fire(AutomationsFireArgs),
    /// Monitor automations for fire drift
    Status(AutomationsStatusArgs),
    /// Delete an automation definition
    Delete(AutomationsDeleteArgs),
}

#[derive(Args)]
pub(crate) struct ProjectsNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: ProjectsCommand,
}

#[derive(Subcommand)]
pub(crate) enum ProjectsCommand {
    /// Upsert every `[work.projects.<id>]` declared in settings
    Upsert(ProjectsUpsertArgs),
}

#[derive(Args)]
pub(crate) struct ProjectsUpsertArgs {
    /// Settings file to read `[work.projects.<id>]` from
    /// (default: ~/.fabro/settings.toml)
    #[arg(long, value_name = "PATH")]
    pub(crate) config: Option<PathBuf>,

    /// Print the declared projects without writing them
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Args)]
pub(crate) struct WorkNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: WorkCommand,
}

/// The observation surface's script-stage door (ADR-0038/0039,
/// denkhaus/work#1107 stage C): the CLI twin of the
/// `fabro_observation_record` agent tool — one endpoint, one
/// authorization, the tool's validation verbatim. A script stage's
/// identity comes from the engine-bound environment; flags override.
#[derive(Args)]
pub(crate) struct ObservationNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: ObservationCommand,
}

#[derive(Subcommand)]
pub(crate) enum ObservationCommand {
    /// Record one observation for a run from a workflow stage
    Record(ObservationRecordArgs),
    /// List a run's observation records (the read door, ADR-0039 stage D)
    List(ObservationListArgs),
    /// Read the global observations feed with the derived triage state —
    /// the triager's worklist read (ADR-0044). Records of
    /// bench-originated runs (labeled `bench=<id>`) never appear
    /// (work#1538); read those with `observation list`
    Feed(ObservationFeedArgs),
    /// Record one triage decision on an observation record (ADR-0044):
    /// `no_filing` — no work item is warranted; the record reads
    /// `reviewed`; `filing_blocked` — a failed filing write parks the
    /// record for the park TTL (work#1585)
    Manage(ObservationManageArgs),
}

#[derive(Args)]
pub(crate) struct ObservationListArgs {
    /// The run whose observation records list
    #[arg(long)]
    pub(crate) run_id: String,
}

#[derive(Args)]
pub(crate) struct ObservationFeedArgs {
    /// The record category; absent lists all
    #[arg(long)]
    pub(crate) category: Option<ObservationCategoryArg>,
    /// The observation's state; absent lists all (none | untriaged |
    /// filed | in_progress | closed | reviewed | filing_blocked). A
    /// note is born `none` — it cannot be triaged (work#2000)
    #[arg(long)]
    pub(crate) triage:   Option<String>,
    /// Exact run id; narrows the feed to one run
    #[arg(long)]
    pub(crate) run_id:   Option<String>,
    /// Case-insensitive text containment over the record body
    #[arg(long)]
    pub(crate) query:    Option<String>,
    /// Sort key: `recorded` (oldest first) or `-recorded` (newest first,
    /// the default)
    #[arg(long)]
    pub(crate) sort:     Option<String>,
    /// Maximum items to return (1-100); also the page size
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub(crate) limit:    Option<u32>,
    /// 1-based results page (default 1)
    #[arg(long)]
    pub(crate) page:     Option<u32>,
}

#[derive(Args)]
pub(crate) struct ObservationManageArgs {
    /// The run that recorded the observation (a full run id)
    #[arg(long)]
    pub(crate) run_id:   String,
    /// The record's per-run seq — its identity beside the run id
    #[arg(long)]
    pub(crate) seq:      u64,
    /// The triage action: `no-filing` (no work item is warranted),
    /// `link-existing` (an already-filed item carries the finding), or
    /// `filing-blocked` (the filing write failed; the record parks for
    /// the park TTL, work#1585)
    #[arg(long = "action", value_enum)]
    pub(crate) action:   ObservationManageActionArg,
    /// Why — the durable rationale the operator and the next pass read
    #[arg(long)]
    pub(crate) reason:   String,
    /// The work item's project id (required with --action link-existing)
    #[arg(long)]
    pub(crate) project:  Option<String>,
    /// The already-filed item's key (required with --action
    /// link-existing)
    #[arg(long = "item-key")]
    pub(crate) item_key: Option<String>,
}

/// The triage action vocabulary as a clap enum, so `--action` refuses
/// typos at the boundary. The clap values stay kebab-case
/// (`no-filing`); the strum Display is the wire's snake_case
/// (`no_filing`) — one vocabulary, one derivation, no hand-written
/// variant→string map (work#1386).
#[derive(Clone, Copy, Debug, strum::Display, clap::ValueEnum)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum ObservationManageActionArg {
    #[value(name = "no-filing")]
    NoFiling,
    #[value(name = "link-existing")]
    LinkExisting,
    /// The park arm (work#1585): the filing write failed — the record
    /// parks for the park TTL and then re-derives untriaged.
    #[value(name = "filing-blocked")]
    FilingBlocked,
}

#[derive(Args)]
pub(crate) struct ObservationRecordArgs {
    /// Whether this entry is a painpoint (friction worth acting on), a
    /// note (context worth keeping, including the explicit
    /// "nothing durable to record" empty entry), or a deferred (a
    /// follow-on work demand deliberately postponed — not run friction)
    #[arg(long)]
    pub(crate) category: ObservationCategoryArg,

    /// The entry as the stage observed it: one durable thought, trimmed
    /// and non-blank, at most 2000 characters
    #[arg(long)]
    pub(crate) text: String,

    /// The run to record for; defaults to the engine-bound FABRO_RUN_ID
    /// of a workflow stage's script
    #[arg(long)]
    pub(crate) run_id: Option<String>,

    /// The Petri execution of the recording stage; defaults to the
    /// engine-bound FABRO_EXECUTION (a stage position is both halves:
    /// --execution with --firing)
    #[arg(long)]
    pub(crate) execution: Option<u64>,

    /// The Petri firing of the recording stage; defaults to the
    /// engine-bound FABRO_FIRING (a stage position is both halves:
    /// --firing with --execution)
    #[arg(long)]
    pub(crate) firing: Option<u64>,
}

/// The category as the CLI offers it, mirroring the agent tool's schema
/// one to one (the words the presence contract teaches).
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum ObservationCategoryArg {
    /// A friction worth acting on: something that slowed this stage down
    /// or will slow the next one
    Painpoint,
    /// Context worth keeping without an action demand — including the
    /// explicit "nothing durable to record" empty entry
    Note,
    /// Follow-on work deliberately postponed ("nachgezogene Arbeiten"):
    /// a demand to be tracked, NOT run friction — deferred is not a
    /// painpoint
    Deferred,
}

impl From<ObservationCategoryArg> for fabro_tool::FabroObservationCategory {
    fn from(category: ObservationCategoryArg) -> Self {
        match category {
            ObservationCategoryArg::Painpoint => Self::Painpoint,
            ObservationCategoryArg::Note => Self::Note,
            ObservationCategoryArg::Deferred => Self::Deferred,
        }
    }
}

/// The work-item facade (ADR-0032 stage 1b): after the cutover this is the
/// host's tracker read path, replacing the `.seeds` file reader. Every verb
/// names its project explicitly — no settings default — so a script line
/// always says which project it means.
#[derive(Subcommand)]
pub(crate) enum WorkCommand {
    /// List a project's open work items
    #[command(alias = "ls")]
    List(WorkListArgs),
    /// Show one work item, body included
    Show(WorkShowArgs),
    /// File a new work item
    Create(WorkCreateArgs),
    /// Close a work item with a reason
    Close(WorkCloseArgs),
    /// Edit a work item's title and/or body
    Update(WorkUpdateArgs),
    /// Assign a work item to a lane, or clear its lane (`--lane none`)
    Lane(WorkLaneArgs),
    /// Set a work item's priority (0-4, 0 is the highest)
    Priority(WorkPriorityArgs),
    /// Place the operator lock on a work item (blocks claiming; the
    /// lane stays untouched)
    Lock(WorkLockArgs),
    /// Lift the operator lock from a work item
    Unlock(WorkLockArgs),
    /// Add a Blocked-By dependency edge: the item is not claimable
    /// while the blocker is open (work#1682)
    Block(WorkBlockArgs),
    /// Remove a Blocked-By dependency edge (work#1682)
    Unblock(WorkBlockArgs),
    /// Release a work item's live claim back to the queue (the operator's
    /// door for a claim a finished run still holds; the run end itself is
    /// claim-blind — HOLD-UNTIL-ADJUDICATION, denkhaus/work#1774)
    Release(WorkReleaseArgs),
    /// Link a work item to an observation record (ADR-0038 backfill)
    Link(WorkLinkArgs),
    /// Remove a work-item observation link
    Unlink(WorkUnlinkArgs),
    /// Show a work item's closure radius: the open items linked to the
    /// observations of its runs (ADR-0038; read door ADR-0039 stage D)
    Radius(WorkRadiusArgs),
    /// Read a work item's comments, oldest first — the answer channel
    /// for parked runs (ADR-0039 stage D part 2)
    Comments(WorkCommentsArgs),
    /// List a project's live claims
    Claims(WorkClaimsArgs),
    /// Refresh the materialized work-item view from the forge
    /// (ADR-0050): one item with `--item`, the project's whole universe
    /// without — the door for foreign edits made directly at the forge
    Refresh(WorkRefreshArgs),
    /// The project registry's operator verbs
    Project(WorkProjectNamespace),
}

/// The `work project` facade: the project registry's operator verbs,
/// none of which name an item.
#[derive(Args)]
pub(crate) struct WorkProjectNamespace {
    #[command(subcommand)]
    pub(crate) command: WorkProjectCommand,
}

#[derive(Subcommand)]
pub(crate) enum WorkProjectCommand {
    /// Delete a work project: its record, its materialized view and its
    /// claim ledger (refused while the project holds live claims; the
    /// tracker repository on the forge is not touched)
    Delete(WorkProjectDeleteArgs),
}

/// The project delete door's args (denkhaus/work#1832): the project id
/// as the positional — the verb names a project, never an item.
#[derive(Args)]
pub(crate) struct WorkProjectDeleteArgs {
    /// Work project id
    pub(crate) project: String,
}

#[derive(Args)]
pub(crate) struct WorkListArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project: String,
    /// Filter by lane name (the server translates it through the project's lane
    /// labels)
    #[arg(long)]
    pub(crate) lane:    Option<String>,
    /// Maximum items to return (1-100)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub(crate) limit:   Option<u32>,
    /// Search title and body for these words, closed items included
    #[arg(long)]
    pub(crate) query:   Option<String>,
    /// Filter by a raw tracker label name (e.g. prio:p0), beside the
    /// project/lane labels
    #[arg(long)]
    pub(crate) label:   Option<String>,
    /// Which states to enumerate: `open` (the default), `closed`, or
    /// `all` — the census read (work#1476)
    #[arg(long)]
    pub(crate) state:   Option<String>,
    /// 1-based results page (limit is the page size)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) page:    Option<u32>,
    /// The previous response's opaque next-page token, verbatim
    /// (work#1476); overrides --page. `--json` prints the envelope with
    /// the next `nextCursor`.
    #[arg(long)]
    pub(crate) cursor:  Option<String>,
    /// Only items with at least one open blocker (work#1682); mutually
    /// exclusive with --ready
    #[arg(long, conflicts_with = "ready")]
    pub(crate) blocked: bool,
    /// Only open items with no open blocker (work#1682) — the claimable
    /// view; mutually exclusive with --blocked
    #[arg(long)]
    pub(crate) ready:   bool,
}

#[derive(Args)]
pub(crate) struct WorkShowArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
}

#[derive(Args)]
pub(crate) struct WorkCreateArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:      String,
    /// Item title
    #[arg(long)]
    pub(crate) title:        String,
    /// Item body
    #[arg(long, conflicts_with = "body_file")]
    pub(crate) body:         Option<String>,
    /// Read the item body from a file (`-` reads stdin)
    #[arg(long, value_name = "PATH", conflicts_with = "body")]
    pub(crate) body_file:    Option<PathBuf>,
    /// Lane to file the item in (translated through the project's lane labels)
    #[arg(long)]
    pub(crate) lane:         Option<String>,
    /// Item type: task, bug, feature or epic — files the `type:<t>` label
    ///
    /// Mandatory on every filing (work#2026, operator decision
    /// 2026-12-07): the server refuses a create without both this and
    /// --priority.
    #[arg(long = "type", value_enum)]
    pub(crate) item_type:    WorkItemTypeArg,
    /// Item priority 0-4 — files the `prio:pN` label
    ///
    /// Mandatory on every filing (work#2026): the server refuses a
    /// create without both this and --type. No silent default — name
    /// the priority.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=4))]
    pub(crate) priority:     u8,
    /// Raw tracker label; repeatable or comma-separated
    #[arg(long = "label", value_delimiter = ',')]
    pub(crate) labels:       Vec<String>,
    /// Observation record this item files from, as `<runId>:<seq>`;
    /// repeatable (ADR-0044: filing IS linking — the server writes the
    /// work-item links in the same request)
    #[arg(long = "link-observation", value_name = "RUN:SEQ")]
    pub(crate) observations: Vec<String>,
}

/// The item-type vocabulary as a clap enum, so `--type` refuses typos at
/// the boundary instead of filing a mangled label. `strum::Display`
/// with kebab-case mirrors clap's ValueEnum naming, which is the label
/// vocabulary's shape.
#[derive(Clone, Copy, Debug, strum::Display, clap::ValueEnum)]
#[strum(serialize_all = "kebab-case")]
pub(crate) enum WorkItemTypeArg {
    Task,
    Bug,
    Feature,
    Epic,
}

#[derive(Args)]
pub(crate) struct WorkCloseArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// Closing reason, posted as the item's close comment
    #[arg(long)]
    pub(crate) reason:   String,
    /// Override an open closure radius (ADR-0038): close even while open
    /// work items are linked to the observations of this item's runs;
    /// the output lists what the override rode over
    #[arg(long)]
    pub(crate) force:    bool,
}

#[derive(Args)]
pub(crate) struct WorkLinkArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// The observation record's run id
    #[arg(long)]
    pub(crate) run:      String,
    /// The observation record's per-run seq (its identity beside the run id)
    #[arg(long)]
    pub(crate) seq:      u64,
}

#[derive(Args)]
pub(crate) struct WorkUnlinkArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// The observation record's run id
    #[arg(long)]
    pub(crate) run:      String,
    /// The observation record's per-run seq
    #[arg(long)]
    pub(crate) seq:      u64,
}

#[derive(Args)]
pub(crate) struct WorkRadiusArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
}

#[derive(Args)]
pub(crate) struct WorkCommentsArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
}

#[derive(Args)]
pub(crate) struct WorkRefreshArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project: String,
    /// Item key (`owner/repo#12`), bare number, or legacy id
    /// (`fabro-d5f0`); omit to refresh the project's whole universe
    #[arg(long)]
    pub(crate) item:    Option<String>,
}

#[derive(Args)]
pub(crate) struct WorkLaneArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// Lane name to assign (validated against the project's declared
    /// lanes), or `none` to clear the item's lane
    #[arg(long)]
    pub(crate) lane:     String,
}

#[derive(Args)]
pub(crate) struct WorkPriorityArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// New priority (0-4, 0 is the highest)
    #[arg(long)]
    pub(crate) priority: u8,
}

/// The lock door's shared args (denkhaus/work#1420): `lock` and
/// `unlock` name the same pair — project and item selector.
#[derive(Args)]
pub(crate) struct WorkLockArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
}

/// One Blocked-By dependency edge (work#1682): the selector's item is
/// blocked by the `--on` item while that item is open.
#[derive(Args)]
pub(crate) struct WorkBlockArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// The blocking item's key or bare number — the dependency
    #[arg(long)]
    pub(crate) on:       String,
}

/// The release door's args (denkhaus/work#1774): the same selector pair
/// the lock and close verbs seat, plus an optional reason — the release
/// record and the cleared tracker label carry it.
#[derive(Args)]
pub(crate) struct WorkReleaseArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:  String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector: String,
    /// Why the claim releases (a default names the operator door when
    /// the verb runs without one)
    #[arg(long)]
    pub(crate) reason:   Option<String>,
}

#[derive(Args)]
pub(crate) struct WorkClaimsArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project: String,
}

#[derive(Args)]
pub(crate) struct WorkUpdateArgs {
    /// Work project id
    #[arg(long)]
    pub(crate) project:   String,
    /// Item key (`owner/repo#12`), bare number, or legacy id (`fabro-d5f0`)
    pub(crate) selector:  String,
    /// New item title (empty keeps the current one)
    #[arg(long)]
    pub(crate) title:     Option<String>,
    /// New item body
    #[arg(long, conflicts_with = "body_file")]
    pub(crate) body:      Option<String>,
    /// Read the new item body from a file (`-` reads stdin)
    #[arg(long)]
    pub(crate) body_file: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct AutomationsBreakerNamespace {
    #[command(subcommand)]
    pub(crate) command: AutomationsBreakerCommand,
}

#[derive(Subcommand)]
pub(crate) enum AutomationsBreakerCommand {
    /// Unlatch a tripped breaker (no-op when clean)
    Reset(AutomationsBreakerResetArgs),
}

#[derive(Args)]
pub(crate) struct AutomationsListArgs;

#[derive(Args)]
pub(crate) struct AutomationsShowArgs {
    /// Automation id
    pub(crate) id: String,
}

#[derive(Args)]
pub(crate) struct AutomationsRunsArgs {
    /// Automation id
    pub(crate) id: String,
}

#[derive(Args)]
pub(crate) struct AutomationsSetScheduleArgs {
    /// Automation id
    pub(crate) id: String,

    /// Five-field UTC cron expression
    #[arg(long = "cron")]
    pub(crate) cron: String,

    /// Schedule trigger id, required when the automation has several
    #[arg(long = "trigger")]
    pub(crate) trigger: Option<String>,
}

#[derive(Args)]
pub(crate) struct AutomationsPauseArgs {
    /// Automation id
    pub(crate) id: String,
}

#[derive(Args)]
pub(crate) struct AutomationsBreakerResetArgs {
    /// Automation id
    pub(crate) id: String,
}

#[derive(Args)]
pub(crate) struct AutomationsFireArgs {
    /// Automation id
    pub(crate) id:    String,
    /// Fire despite an overlapping non-terminal run of this automation
    /// (overrides the automation's on_overlap=skip refusal)
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Args)]
pub(crate) struct AutomationsStatusArgs {
    /// Re-check every 30 seconds until interrupted
    #[arg(long = "watch")]
    pub(crate) watch: bool,
}

#[derive(Args)]
pub(crate) struct AutomationsDeleteArgs {
    /// Automation id or exact name
    pub(crate) id_or_name: String,
}

#[derive(Args)]
pub(crate) struct VariableNamespace {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    #[command(subcommand)]
    pub(crate) command: VariableCommand,
}

#[derive(Subcommand)]
pub(crate) enum VariableCommand {
    /// List variables
    #[command(alias = "ls")]
    List(VariableListArgs),
    /// Get a variable value
    Get(VariableGetArgs),
    /// Remove a variable
    Rm(VariableRmArgs),
    /// Set a variable value
    Set(VariableSetArgs),
}

#[derive(Args)]
pub(crate) struct ApiNamespace {
    #[command(subcommand)]
    pub(crate) command: ApiCommand,
}

#[derive(Subcommand, strum::IntoStaticStr)]
pub(crate) enum ApiCommand {
    /// GET an API path and print the raw response body (read-only; ADR-0019)
    #[strum(serialize = "api get")]
    Get(ApiGetArgs),
}

#[derive(Args)]
pub(crate) struct ApiGetArgs {
    /// API path after /api/v1, query string allowed (e.g. /runs?limit=3).
    /// A leading /api/v1 is accepted and stripped; the verb prefixes the
    /// API base itself. Writes stay engine-mediated (ADR-0019): GET only.
    pub(crate) path: String,

    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct ServerNamespace {
    #[command(subcommand)]
    pub(crate) command: ServerCommand,
}

use fabro_server::serve::ServeArgs;

#[derive(Args)]
pub(crate) struct ServerStartArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    /// Run in the foreground instead of daemonizing
    #[arg(long)]
    pub(crate) foreground: bool,

    #[command(flatten)]
    pub(crate) serve_args: ServeArgs,
}

#[derive(Args)]
pub(crate) struct ServerStopArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    /// Seconds to wait for graceful shutdown before SIGKILL
    #[arg(long, default_value = "10")]
    pub(crate) timeout: u64,
}

#[derive(Args)]
pub(crate) struct ServerStatusArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    /// Output as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args)]
pub(crate) struct ServerRestartArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    /// Seconds to wait for graceful shutdown before SIGKILL
    #[arg(long, default_value = "10")]
    pub(crate) timeout: u64,

    /// Run in the foreground instead of daemonizing
    #[arg(long)]
    pub(crate) foreground: bool,

    #[command(flatten)]
    pub(crate) serve_args: ServeArgs,
}

#[derive(Args)]
pub(crate) struct ServerServeArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    #[command(flatten)]
    pub(crate) serve_args: ServeArgs,
}

#[derive(Subcommand)]
pub(crate) enum ServerCommand {
    /// Start the HTTP API server
    Start(ServerStartArgs),
    /// Stop the HTTP API server
    Stop(ServerStopArgs),
    /// Stop and restart the HTTP API server
    Restart(ServerRestartArgs),
    /// Show server status
    Status(ServerStatusArgs),
    /// Internal: run the server process (spawned by `start`)
    #[command(name = "__serve", hide = true)]
    Serve(ServerServeArgs),
}

#[derive(Args)]
pub(crate) struct SystemNamespace {
    #[command(subcommand)]
    pub(crate) command: SystemCommand,
}

#[derive(Subcommand)]
pub(crate) enum SystemCommand {
    /// Show server runtime information
    Info(SystemInfoArgs),
    /// Delete old workflow runs
    Prune(RunsPruneArgs),
    /// Show disk usage
    Df(DfArgs),
    /// Show which server filesystem is full and what the last reap freed
    Stats(StatsArgs),
    /// Stream run events from the server
    Events(SystemEventsArgs),
    /// Inspect and repair durable server data
    Repair(SystemRepairArgs),
}

#[derive(Args)]
pub(crate) struct WorkflowNamespace {
    #[command(subcommand)]
    pub(crate) command: WorkflowCommand,
}

#[derive(Subcommand)]
pub(crate) enum WorkflowCommand {
    /// List available workflows
    #[command(alias = "ls")]
    List(WorkflowListArgs),
    /// Create a new workflow
    Create(WorkflowCreateArgs),
    /// Show a stored workflow version from the server
    Show(WorkflowShowArgs),
}

#[derive(Args)]
pub(crate) struct RepoNamespace {
    #[command(subcommand)]
    pub(crate) command: RepoCommand,
}

#[derive(Subcommand)]
pub(crate) enum RepoCommand {
    /// Initialize a new project
    Init(RepoInitArgs),
    /// Remove .fabro/ project directory
    Deinit,
}

#[derive(Args)]
pub(crate) struct RepoInitArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,
}

#[derive(Args)]
pub(crate) struct DoctorArgs {
    #[command(flatten)]
    pub(crate) target: ServerTargetArgs,

    /// Show detailed information for each check
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum InstallGitHubStrategyArg {
    #[value(name = "token")]
    Token,
    App,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum InstallCommand {
    /// Configure GitHub integration (token or GitHub App)
    Github(InstallGithubArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct InstallGithubArgs {
    /// GitHub authentication strategy (requires --non-interactive)
    #[arg(long)]
    pub(crate) strategy: Option<InstallGitHubStrategyArg>,

    /// GitHub App owner: `personal` or `org:<slug>` (app only, requires
    /// --non-interactive)
    #[arg(long)]
    pub(crate) owner: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct InstallNonInteractiveArgs {
    #[arg(long, hide = true)]
    pub(crate) llm_provider: Option<ProviderId>,

    #[arg(long, hide = true)]
    pub(crate) llm_api_key_stdin: bool,

    #[arg(long, hide = true)]
    pub(crate) llm_api_key_env: Option<String>,

    /// Skip LLM setup entirely; install completes with zero LLM credentials
    #[arg(
        long,
        hide = true,
        conflicts_with_all = ["llm_provider", "llm_api_key_stdin", "llm_api_key_env"]
    )]
    pub(crate) skip_llm: bool,

    #[arg(long, hide = true)]
    pub(crate) github_strategy: Option<InstallGitHubStrategyArg>,

    #[arg(long, hide = true)]
    pub(crate) github_owner: Option<String>,

    #[arg(long, hide = true)]
    pub(crate) github_username: Option<String>,

    #[arg(long, hide = true)]
    pub(crate) overwrite_settings: bool,

    #[arg(long, hide = true)]
    pub(crate) keep_existing_settings: bool,

    #[arg(long, hide = true)]
    pub(crate) run_doctor: bool,
}

#[derive(Args)]
pub(crate) struct InstallArgs {
    #[command(flatten)]
    pub(crate) storage_dir: StorageDirArgs,

    /// Base URL for the web UI (used for OAuth callback URLs and generated
    /// settings)
    #[arg(long, default_value_t = default_web_url())]
    pub(crate) web_url: String,

    /// Run install without prompts; use hidden scripted flags for inputs
    #[arg(long, global = true)]
    pub(crate) non_interactive: bool,

    #[command(flatten)]
    pub(crate) scripted: InstallNonInteractiveArgs,
}

#[derive(Args)]
pub(crate) struct UninstallArgs {
    /// Skip confirmation prompt
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Args)]
pub(crate) struct ProviderNamespace {
    #[command(subcommand)]
    pub(crate) command: ProviderCommand,
}

#[derive(Args)]
pub(crate) struct AuthNamespace {
    #[command(subcommand)]
    pub(crate) command: AuthCommand,
}

#[derive(Subcommand)]
pub(crate) enum AuthCommand {
    /// Log in to a Fabro server
    Login(AuthLoginArgs),
    /// Log out from a Fabro server
    Logout(AuthLogoutArgs),
    /// Show offline CLI auth status
    Status(AuthStatusArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct AuthLoginArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Log in with a dev-token instead of browser OAuth
    #[arg(long, conflicts_with_all = ["no_browser", "timeout"])]
    pub(crate) dev_token: Option<String>,

    /// Print the browser URL instead of opening it automatically
    #[arg(long)]
    pub(crate) no_browser: bool,

    /// Timeout in seconds waiting for the browser flow to complete
    #[arg(long, default_value_t = 300)]
    pub(crate) timeout: u64,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct AuthLogoutArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,

    /// Log out from every stored server
    #[arg(long)]
    pub(crate) all: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct AuthStatusArgs {
    #[command(flatten)]
    pub(crate) server: ServerTargetArgs,
}

#[derive(Subcommand)]
pub(crate) enum ProviderCommand {
    /// Log in to an LLM provider
    Login(ProviderLoginArgs),
}

#[derive(Args)]
pub(crate) struct CompletionArgs {
    /// Shell to generate completions for
    pub shell: clap_complete::Shell,
}

fn parse_reasoning_effort_arg(value: &str) -> Result<ReasoningEffort, String> {
    value.parse().map_err(|_| {
        format!(
            "unknown reasoning effort '{value}'; expected one of: {}",
            ReasoningEffort::ALL
                .into_iter()
                .map(ReasoningEffort::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

#[cfg(test)]
mod run_selection_grammar_tests {
    use crate::commands::run::test_support::parse_run_args;

    #[test]
    fn run_selection_accepts_independent_resource_flags() {
        for flags in [
            vec![
                "review",
                "--workflow-repo",
                "acme/workflows",
                "--workflow-ref",
                "refs/tags/v1",
                "--target-repo",
                "acme/app",
                "--target-branch",
                "release/topic",
            ],
            vec!["./review.toml", "--target-from", "../app"],
        ] {
            assert!(parse_run_args(flags).is_ok());
        }
    }

    #[test]
    fn run_selection_requires_modifier_owners_and_exclusive_targets() {
        for flags in [
            vec!["review", "--workflow-ref", "v1"],
            vec!["review", "--target-branch", "release"],
            vec!["review", "--target-from", ".", "--target-repo", "acme/app"],
            vec!["--workflow-repo", "acme/workflows"],
        ] {
            assert!(parse_run_args(flags).is_err());
        }
    }
}
