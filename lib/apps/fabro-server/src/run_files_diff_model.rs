//! Pure git-patch grammar for the Run Files door: unified-diff text in,
//! classified per-file sections, paths, and line stats out.
//!
//! Split out of `run_files.rs` (denkhaus/work#1472): the two patch
//! producers — the live sandbox's `git diff` and the stored terminal
//! patch — both feed this one parser, while the materialization ladders in
//! `run_files.rs` own only orchestration (projection load, sandbox
//! reconnect, fallback selection, envelope assembly). Everything here is
//! synchronous and independent of `AppState`, sandboxes, and stores, so
//! the grammar is exercised table-driven without the endpoint harness.

use std::borrow::Cow;

use fabro_api::types::{DiffStats, FileDiffChangeKind};

/// One `diff --git` section of a multi-file patch: the header line, the
/// extended-header/hunk body, and the section's full text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PatchSection<'a> {
    pub(crate) header_line: &'a str,
    pub(crate) body:        &'a str,
    pub(crate) text:        &'a str,
}

/// Split a patch into its `diff --git` sections. Text before the first
/// header is dropped; a patch with no header yields no sections.
pub(crate) fn split_patch_sections(patch: &str) -> Vec<PatchSection<'_>> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }

    starts
        .iter()
        .enumerate()
        .map(|(idx, start)| {
            let end = starts.get(idx + 1).copied().unwrap_or(patch.len());
            let text = &patch[*start..end];
            let header_end = text.find('\n').map_or(text.len(), |pos| pos + 1);
            PatchSection {
                header_line: &text[..header_end],
                body: &text[header_end..],
                text,
            }
        })
        .collect()
}

/// Classify a section's change kind from its extended-header body.
/// Marker precedence: symlink mode, submodule mode, new-file, deleted-file,
/// rename pair, then plain modification.
pub(crate) fn classify_section(section: &PatchSection<'_>) -> FileDiffChangeKind {
    if section
        .body
        .lines()
        .any(|line| patch_mode_line_matches(line, "120000"))
    {
        return FileDiffChangeKind::Symlink;
    }
    if section
        .body
        .lines()
        .any(|line| patch_mode_line_matches(line, "160000"))
    {
        return FileDiffChangeKind::Submodule;
    }
    if section
        .body
        .lines()
        .any(|line| line.starts_with("new file mode "))
    {
        return FileDiffChangeKind::Added;
    }
    if section
        .body
        .lines()
        .any(|line| line.starts_with("deleted file mode "))
    {
        return FileDiffChangeKind::Deleted;
    }
    let mut has_rename_from = false;
    let mut has_rename_to = false;
    for line in section.body.lines() {
        has_rename_from |= line.starts_with("rename from ");
        has_rename_to |= line.starts_with("rename to ");
    }
    if has_rename_from && has_rename_to {
        return FileDiffChangeKind::Renamed;
    }
    FileDiffChangeKind::Modified
}

/// A section is binary when git emitted its `Binary files … differ` marker.
pub(crate) fn section_is_binary(section: &PatchSection<'_>) -> bool {
    section
        .body
        .lines()
        .any(|line| line.starts_with("Binary files ") && line.trim_end().ends_with(" differ"))
}

/// Resolve the section's old/new display names: `---`/`+++` file markers
/// win, the `diff --git` header is the fallback, and `Added`/`Deleted`
/// sections blank out the missing side.
pub(crate) fn section_paths(
    section: &PatchSection<'_>,
    kind: Option<FileDiffChangeKind>,
) -> (String, String) {
    let mut old_marker = None;
    let mut new_marker = None;
    for line in section.body.lines() {
        if old_marker.is_none() {
            old_marker = parse_patch_path_marker(line, "--- ", "a/");
        }
        if new_marker.is_none() {
            new_marker = parse_patch_path_marker(line, "+++ ", "b/");
        }
    }

    let (header_old, header_new) = extract_diff_header_paths(section.header_line);
    let old_name = old_marker
        .or_else(|| header_old.map(Cow::into_owned))
        .unwrap_or_default();
    let new_name = new_marker
        .or_else(|| header_new.map(Cow::into_owned))
        .unwrap_or_default();

    match kind {
        Some(FileDiffChangeKind::Added) => (String::new(), new_name),
        Some(FileDiffChangeKind::Deleted) => (old_name, String::new()),
        _ => (old_name, new_name),
    }
}

fn parse_patch_path_marker(line: &str, marker: &str, side_prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(marker)?;
    let path = rest.split('\t').next().unwrap_or(rest).trim_end();
    if path == "/dev/null" {
        return Some(String::new());
    }
    Some(path.strip_prefix(side_prefix).unwrap_or(path).to_string())
}

/// A section is sensitive when either header-side path is sensitive.
pub(crate) fn section_is_sensitive(
    section: &PatchSection<'_>,
    is_sensitive_fn: fn(&str) -> bool,
) -> bool {
    let (old_path, new_path) = extract_diff_header_paths(section.header_line);
    old_path.as_deref().is_some_and(is_sensitive_fn)
        || new_path.as_deref().is_some_and(is_sensitive_fn)
}

/// Line stats for a section's textual hunks. Sensitive, binary, symlink,
/// and submodule sections contribute nothing.
pub(crate) fn section_to_stats(
    section: &PatchSection<'_>,
    is_sensitive_fn: fn(&str) -> bool,
) -> DiffStats {
    if section_is_sensitive(section, is_sensitive_fn)
        || section_is_binary(section)
        || matches!(
            classify_section(section),
            FileDiffChangeKind::Symlink | FileDiffChangeKind::Submodule
        )
    {
        return DiffStats::default();
    }

    let mut stats = DiffStats::default();
    for line in section.body.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        match line.as_bytes().first() {
            Some(b'+') => stats.additions = stats.additions.saturating_add(1),
            Some(b'-') => stats.deletions = stats.deletions.saturating_add(1),
            _ => {}
        }
    }
    stats
}

fn patch_mode_line_matches(line: &str, mode: &str) -> bool {
    let line = line.trim_end();
    if let Some(rest) = line
        .strip_prefix("new file mode ")
        .or_else(|| line.strip_prefix("deleted file mode "))
        .or_else(|| line.strip_prefix("old mode "))
        .or_else(|| line.strip_prefix("new mode "))
    {
        return rest == mode;
    }
    line.strip_prefix("index ")
        .and_then(|rest| rest.split_whitespace().last())
        == Some(mode)
}

/// Parse both `a/<old>` and `b/<new>` paths from a `diff --git` header
/// line. Either side may be absent for pathological or malformed headers.
/// Git C-quotes a side whose path contains special characters (quotes,
/// tabs, non-ASCII bytes); quoted sides are unquoted, so their names —
/// and the sensitivity checks that read them — survive.
pub(crate) fn extract_diff_header_paths(
    header_line: &str,
) -> (Option<Cow<'_, str>>, Option<Cow<'_, str>>) {
    let Some(trimmed) = header_line.strip_prefix("diff --git ") else {
        return (None, None);
    };
    let trimmed = trimmed.strip_suffix('\n').unwrap_or(trimmed);

    // Format: `a/<old> b/<new>`, each side either bare (git quotes any path
    // that would not survive a whitespace split) or C-quoted.
    let Some((first, rest)) = take_header_path(trimmed) else {
        return (None, None);
    };
    let Some((second, _)) = take_header_path(rest.trim_start()) else {
        // No b-side — emit the a-side alone if it carries the marker.
        return (strip_side_marker(first, "a/"), None);
    };
    (
        strip_side_marker(first, "a/"),
        strip_side_marker(second, "b/"),
    )
}

/// One parsed header side: a bare run of non-whitespace, or the decoded
/// body of a C-quoted string (owning, since escape decoding allocates).
enum HeaderSide<'a> {
    Bare(&'a str),
    Quoted(String),
}

/// Strip the `a/` or `b/` side marker off a parsed header side, yielding the
/// repo-relative path. A side that does not carry the marker yields `None`.
fn strip_side_marker<'a>(side: HeaderSide<'a>, marker: &str) -> Option<Cow<'a, str>> {
    match side {
        HeaderSide::Bare(path) => path.strip_prefix(marker).map(Cow::Borrowed),
        HeaderSide::Quoted(path) => path
            .strip_prefix(marker)
            .map(|stripped| Cow::Owned(stripped.to_string())),
    }
}

/// Take one path side off the front of a header: a C-quoted string or a
/// bare run of non-whitespace. Returns the unquoted path and the
/// unconsumed remainder.
fn take_header_path(input: &str) -> Option<(HeaderSide<'_>, &str)> {
    if let Some(inner) = input.strip_prefix('"') {
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in inner.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = Some(idx);
                break;
            }
        }
        let end = end?;
        let rest = &inner[end + 1..];
        return Some((
            HeaderSide::Quoted(unquote_git_path(&inner[..end]).into_owned()),
            rest,
        ));
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Some((HeaderSide::Bare(&input[..end]), &input[end..]))
}

/// Decode a git C-quoted path body (the text between the quotes). Named
/// escapes map to their bytes and `\NNN` octal escapes to raw bytes; a
/// body that is not valid UTF-8 after decoding is replaced lossily. A
/// body without escapes borrows through unchanged.
fn unquote_git_path(quoted_body: &str) -> Cow<'_, str> {
    if !quoted_body.contains('\\') {
        return Cow::Borrowed(quoted_body);
    }

    let bytes = quoted_body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if byte != b'\\' {
            out.push(byte);
            idx += 1;
            continue;
        }
        let Some(&escaped) = bytes.get(idx + 1) else {
            out.push(b'\\');
            idx += 1;
            continue;
        };
        idx += 2;
        match escaped {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'v' => out.push(0x0b),
            b'f' => out.push(0x0c),
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                let mut digits = 1;
                while digits < 3 {
                    match bytes.get(idx) {
                        Some(&digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            idx += 1;
                            digits += 1;
                        }
                        _ => break,
                    }
                }
                out.push(u8::try_from(value).unwrap_or(0xff));
            }
            other => {
                // Unknown escape: keep the backslash and the character.
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_files_security::is_sensitive;

    #[test]
    fn split_patch_sections_returns_one_section_per_diff_header() {
        let patch = "preamble\ndiff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/b.rs b/b.rs\n@@ -1 +1 @@\n-c\n+d\n";
        let sections = split_patch_sections(patch);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].header_line, "diff --git a/a.rs b/a.rs\n");
        assert!(sections[0].text.contains("-a\n+b\n"));
        assert_eq!(sections[1].header_line, "diff --git a/b.rs b/b.rs\n");
    }

    #[test]
    fn classify_section_detects_change_kinds() {
        let cases = [
            (
                "diff --git a/new.rs b/new.rs\nnew file mode 100755\n--- /dev/null\n+++ b/new.rs\n",
                FileDiffChangeKind::Added,
            ),
            (
                "diff --git a/old.rs b/old.rs\ndeleted file mode 100644\n--- a/old.rs\n+++ /dev/null\n",
                FileDiffChangeKind::Deleted,
            ),
            (
                "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n",
                FileDiffChangeKind::Renamed,
            ),
            (
                "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n",
                FileDiffChangeKind::Symlink,
            ),
            (
                "diff --git a/vendor/lib b/vendor/lib\nindex 1111111..2222222 160000\n",
                FileDiffChangeKind::Submodule,
            ),
            (
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n",
                FileDiffChangeKind::Modified,
            ),
        ];

        for (patch, expected) in cases {
            let section = split_patch_sections(patch).pop().expect("section");
            assert_eq!(classify_section(&section), expected);
        }
    }

    #[test]
    fn section_is_binary_detects_binary_marker() {
        let section = split_patch_sections(
            "diff --git a/image.png b/image.png\nBinary files a/image.png and b/image.png differ\n",
        )
        .pop()
        .expect("section");
        assert!(section_is_binary(&section));
    }

    #[test]
    fn section_paths_uses_file_markers_and_missing_side_conventions() {
        let added = split_patch_sections(
            "diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new.rs\n",
        )
        .pop()
        .expect("section");
        assert_eq!(
            section_paths(&added, Some(FileDiffChangeKind::Added)),
            (String::new(), "new.rs".to_string())
        );

        let deleted = split_patch_sections(
            "diff --git a/old.rs b/old.rs\ndeleted file mode 100644\n--- a/old.rs\n+++ /dev/null\n",
        )
        .pop()
        .expect("section");
        assert_eq!(
            section_paths(&deleted, Some(FileDiffChangeKind::Deleted)),
            ("old.rs".to_string(), String::new())
        );

        let renamed = split_patch_sections(
            "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n--- a/old.rs\n+++ b/new.rs\n",
        )
        .pop()
        .expect("section");
        assert_eq!(
            section_paths(&renamed, Some(FileDiffChangeKind::Renamed)),
            ("old.rs".to_string(), "new.rs".to_string())
        );
    }

    #[test]
    fn section_to_stats_counts_content_lines_only() {
        let patch = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
-old
+new
+extra
";
        let section = split_patch_sections(patch).pop().expect("section");
        let stats = section_to_stats(&section, is_sensitive);
        assert_eq!(stats.additions, 2);
        assert_eq!(stats.deletions, 1);
    }

    #[test]
    fn section_to_stats_skips_sensitive_binary_symlink_and_submodule_sections() {
        let cases = [
            "\
diff --git a/.env.production b/.env.production
--- a/.env.production
+++ b/.env.production
@@ -1 +1 @@
-SECRET=old
+SECRET=new
",
            "\
diff --git a/image.png b/image.png
Binary files a/image.png and b/image.png differ
",
            "\
diff --git a/link b/link
new file mode 120000
--- /dev/null
+++ b/link
@@ -0,0 +1 @@
+target
",
            "\
diff --git a/vendor/lib b/vendor/lib
index 1111111..2222222 160000
--- a/vendor/lib
+++ b/vendor/lib
@@ -1 +1 @@
-Subproject commit 1111111
+Subproject commit 2222222
",
        ];

        for patch in cases {
            let section = split_patch_sections(patch).pop().expect("section");
            let stats = section_to_stats(&section, is_sensitive);
            assert_eq!(stats.additions, 0);
            assert_eq!(stats.deletions, 0);
        }
    }

    #[test]
    fn extract_diff_header_paths_pulls_both_sides_from_header() {
        let (old, new) = extract_diff_header_paths("diff --git a/src/foo.rs b/src/bar.rs\n");
        assert_eq!(
            (old.as_deref(), new.as_deref()),
            (Some("src/foo.rs"), Some("src/bar.rs"))
        );

        let (old, new) = extract_diff_header_paths("diff --git a/plain.rs b/plain.rs");
        assert_eq!(
            (old.as_deref(), new.as_deref()),
            (Some("plain.rs"), Some("plain.rs"))
        );
    }

    // ── Red-first pin (denkhaus/work#1472) ────────────────────────────────
    // Before the split, quoted sides silently yielded (None, None): git
    // C-quotes a header side whenever the path contains special characters,
    // so such files lost their names AND bypassed sensitivity detection.

    #[test]
    fn extract_diff_header_paths_unquotes_c_quoted_sides() {
        // A path containing a double quote forces git to quote the side.
        let header = "diff --git \"a/we\\\"ird.rs\" \"b/we\\\"ird.rs\"\n";
        let (old, new) = extract_diff_header_paths(header);
        assert_eq!(
            (old.as_deref(), new.as_deref()),
            (Some("we\"ird.rs"), Some("we\"ird.rs"))
        );
    }

    #[test]
    fn quoted_header_paths_drive_sensitivity_detection() {
        // A `.pem` basename containing a quote forces git to C-quote the
        // header side; before the split, quoted sides yielded (None, None),
        // so the section's sensitivity check was silently bypassed.
        let patch =
            "diff --git \"a/we\\\"ird.pem\" \"b/we\\\"ird.pem\"\n@@ -1 +1 @@\n-secret\n+value\n";
        let section = split_patch_sections(patch).pop().expect("section");
        assert!(
            section_is_sensitive(&section, is_sensitive),
            "quoted sensitive path must still be detected"
        );
        assert_eq!(
            section_to_stats(&section, is_sensitive),
            DiffStats::default()
        );
    }

    #[test]
    fn quoted_header_octal_escapes_decode_lossily() {
        // 0xC3 0xA9 is "é" in UTF-8; git octal-escapes non-ASCII path bytes
        // when core.quotePath is on.
        let header = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"";
        let (old, new) = extract_diff_header_paths(header);
        assert_eq!(old.as_deref(), Some("café.txt"));
        assert_eq!(new.as_deref(), Some("café.txt"));

        // Invalid UTF-8 bytes decode lossily instead of failing the header.
        let (old, _) = extract_diff_header_paths("diff --git \"a/\\377.bin\" \"b/\\377.bin\"");
        assert_eq!(old.as_deref(), Some("\u{fffd}.bin"));
    }

    #[test]
    fn quoted_sides_containing_marker_substrings_split_correctly() {
        // The old parser split at the LAST literal " b/", which lands inside
        // the quoted path here; token parsing keeps both sides intact.
        let header = "diff --git \"a/x b/y.rs\" \"b/x b/y.rs\"";
        let (old, new) = extract_diff_header_paths(header);
        assert_eq!(old.as_deref(), Some("x b/y.rs"));
        assert_eq!(new.as_deref(), Some("x b/y.rs"));
    }

    // ── Truncated patches ─────────────────────────────────────────────────

    #[test]
    fn grammar_survives_truncated_patches() {
        let cases = [
            // Cut mid-hunk: no trailing newline, partial last line.
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-old\n+ne",
            // Cut after the file markers, before any hunk.
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n",
            // Cut mid-extended-header: rename pair incomplete, so the
            // section falls back to Modified.
            "diff --git a/old.rs b/new.rs\nrename from old.rs\n",
            // Bare header only: no body at all.
            "diff --git a/a.rs b/a.rs",
        ];

        for patch in cases {
            let section = split_patch_sections(patch)
                .pop()
                .expect("section survives truncation");
            // Whatever kind is derivable, paths and stats still parse without
            // panicking, and content-line counting sees only what is present.
            let _ = section_paths(&section, Some(classify_section(&section)));
            let _ = section_to_stats(&section, is_sensitive);
        }

        // The mid-hunk cut still counts the lines that survived.
        let section = split_patch_sections(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-old\n+ne",
        )
        .pop()
        .expect("section");
        let stats = section_to_stats(&section, is_sensitive);
        assert_eq!((stats.additions, stats.deletions), (1, 1));

        // The incomplete rename pair classifies as Modified, not Renamed.
        let section = split_patch_sections("diff --git a/old.rs b/new.rs\nrename from old.rs\n")
            .pop()
            .expect("section");
        assert_eq!(classify_section(&section), FileDiffChangeKind::Modified);
    }
}
