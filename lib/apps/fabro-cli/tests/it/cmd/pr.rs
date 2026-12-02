use fabro_test::{fabro_snapshot, test_context};

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.pr();
    cmd.arg("--help");
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    Pull request operations

    Usage: fabro pr [OPTIONS] <COMMAND>

    Commands:
      create           Create a pull request from a completed run
      link             Link or replace the GitHub pull request associated with a run
      unlink           Unlink the pull request associated with a run
      view             View pull request details
      merge            Merge a pull request
      close            Close a pull request
      list             List a repository's pull requests (the label door, ADR-0040)
      merge-by-id      Merge a repository pull request by its provider-stable id
      push-resolution  Push a conflict resolution onto a session pull request's head branch (denkhaus/work#1869 — the merger's session resolve push door)
      help             Print this message or the help of the given subcommand(s)

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}
