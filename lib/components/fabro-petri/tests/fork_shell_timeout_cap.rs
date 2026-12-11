//! Fork presence pin (denkhaus/work#2136): the run shell tool the vendored
//! pebble grants agent sessions STATES its timeout cap — the default 600000
//! ms bound and the clamp a request above it gets — instead of clamping
//! silently. The finding: an implementer passed `timeout_ms` 900000, the
//! call died at exactly 600 s with zero output, and the description said
//! nothing about any cap; the honest-cap arm of the fix lands in the
//! vendored fork tree
//! (`vendor/pebble/crates/pebble-coding-agent/src/tools/fork_timeout_cap.rs`,
//! wired into `make_shell_tool_with_options`). A `just vendor import` from
//! a fork state without the feature would rewrite the tree cleanly and
//! silently restore the silent clamp. This test lives on the Fabro side of
//! the vendor seam: it fails when that happens, and the fix is restoring
//! the fork feature, never relaxing the pin. It goes through the vendored
//! crate's PUBLIC tool builder — the same seam the run session's shell tool
//! is built through — so it pins behavior, not text.

use pebble_coding_agent::tools::{NativeToolOptions, make_shell_tool_with_options};

#[test]
fn the_shell_tool_description_states_the_timeout_cap_it_clamps_at() {
    let description = make_shell_tool_with_options(&NativeToolOptions::default())
        .definition()
        .description
        .clone();

    // The cap and the default, formatted from the options (work#1837: a
    // bound stated in testable terms, never typed into prose twice).
    assert!(description.contains("600000"), "got: {description}");
    assert!(description.contains("10000"), "got: {description}");
    // What the executor does beyond the bound: clamp, then time out.
    assert!(
        description.contains("clamped down to the cap"),
        "got: {description}"
    );
    assert!(
        description.contains("stopped and reported as timed_out"),
        "got: {description}"
    );
}

#[test]
fn the_stated_cap_follows_the_options_not_a_hardcoded_number() {
    let options = NativeToolOptions {
        default_command_timeout_ms: 25_000,
        max_command_timeout_ms:     45_000,
    };
    let description = make_shell_tool_with_options(&options)
        .definition()
        .description
        .clone();

    assert!(description.contains("45000"), "got: {description}");
    assert!(!description.contains("600000"), "got: {description}");
}
