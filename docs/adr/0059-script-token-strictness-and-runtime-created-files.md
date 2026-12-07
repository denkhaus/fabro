# ADR-0059: Script-token strictness — runtime-created files are unsupported in command position

- Status: Accepted
- Date: 2026-12-07
- Deciders: agent (implementer pass, denkhaus/work#1851)
- Related: ADR-0008 (the workflow version is the closure unit),
  denkhaus/work#1356 (script tokens ride the version),
  denkhaus/work#1428 (the review cycle that surfaced the conflict),
  run 01M8Q1TN7PT9XGXCJGF53CD55R (deferred observation seq 28)

## Context

Since work#1356 (commit `06416f383`), a command node's `script`
attribute is read for file tokens: a token in **command position** (the
word the shell runs — the first word of the script or the first after a
separator) is a mandatory package-root file reference whose bytes ride
the workflow version; a token in **argument position** is a file
reference only when the package carries the file at collection time,
and otherwise is treated as a runtime path (a file the script creates,
tests, or names at run time).

The strict half broke a real workflow class: a graph whose command
token names a file that is legitimately absent from the source tree
because something creates it at run time. The bundler/collector/closure
refused the workflow with `MissingFile`/`MissingScriptFile` even though
the run would have created the file before the stage executed. A run
(01M8Q1TN7PT9XGXCJGF53CD55R) hit this as a pre-existing gate red and
its opportunistic leniency relaxation was reverted as out-of-scope; the
reviewer demanded a deliberate policy decision instead.

## Decision

**Strictness stays; runtime-created command tokens are unsupported.**

1. A command-position script token MUST resolve to a regular file in
   the workflow source package at collection time. A file that exists
   only at run time cannot ride the version: the workflow version is
   the closure unit (ADR-0008) — its id hashes the script bytes, and
   fork/retry/resume rebuild the run checkout from the version's files.
   A runtime-created command token would make the version
   non-deterministic and the rebuilt checkout without the command it
   needs to run.
2. The sanctioned pattern for run-time-created paths is **argument
   position**: `script="nu scripts/check.nu out/report.json"` commits
   `scripts/check.nu` (command position, strict) and leaves
   `out/report.json` free to be a runtime path (argument position,
   collected only when the package happens to carry it). The command
   itself — the interpreter or script the shell executes — is always
   source material.
3. No annotation-based escape (an opt-out marker for tokens that
   resolve at run time) is introduced: it would re-open the exact hole
   strictness closed (a version whose command set is not fully known at
   collection time) and adds a second way to say what argument position
   already says.
4. The refusal is an authoring-time error with the token, its line, and
   its graph (`MissingScriptFile`), and states the remedy: commit the
   command-position script, or move the run-time-created path into
   argument position. The version closure (`fabro-workflow-version`)
   keeps its strict `MissingFile` check as a version-integrity check:
   a stored version that lost a script file it references is corrupt,
   not a runtime-path case.

## Consequences

- Workflows that generated their own command scripts at run time must
  commit those scripts to the source package (or invoke a committed
  wrapper in command position and pass the generated path as an
  argument).
- The semantics are pinned by tests at every seam: the
  `fabro-manifest` bundler and version collector refuse a missing
  command-position token with line and token (and accept runtime paths
  in argument position), and the `fabro-workflow-version` closure
  refuses a version missing its script file.
- Authoring documentation (`docs/public/reference/dot-language.mdx`)
  states the rule so it is discoverable before the refusal.
