#!/usr/bin/env nu
# lint-nu: side-effect-free lint for every nushell script the repo ships.
#
# Two layers, both born from real incidents:
#   1. parse  — `nu --ide-check` reports Error-severity diagnostics
#      (unbalanced delimiters, bad syntax). Parse-only by design: a bare
#      `source <file>` would auto-invoke the script's `def main`.
#   2. interpolated-regex scan — an interpolated string (`$'...'`/`$"..."`)
#      evaluates EVERY `(...)` as a subexpression, so a regex group like
#      `(?P<sha>...)` parses clean and dies at RUNTIME with
#      `Command ?P<sha>... not found` (scripts/verify.nu, run
#      01M2GVW7GGGB's implementer). `nu --ide-check` and `nu-check` both
#      miss this class — the scan is the only reliable detector.
#
# Scope: repo scripts/ plus every workflow's loop assets. The qualitygate
# (fabro-bfe1) previously walked ONLY develop scripts — this is the
# full-repo replacement, wired into `.fabro/scripts/battery-runner.nu
# lint` (the single lint entry, fabro-0d77); `just lint-nu` is the
# manual alias.

def script-paths [] {
    (glob scripts/*.nu)
    | append (glob .fabro/workflows/*/scripts/*.nu)
    | append (glob scripts/**/*.nu)
    | append (glob .fabro/scripts/*.nu)
    | uniq
    | sort
}

def parse-check [file: string] {
    # --ide-check exits 0 even on parse errors: diagnostics are JSON lines
    # on stdout; an Error-severity line is the failure signal.
    let res = (do { ^nu --ide-check 10 $file } | complete)
    let errors = ($res.stdout | lines | where {|l| $l | str contains '"severity":"Error"' })
    if ($errors | is-not-empty) {
        print $"parse FAILED: ($file)"
        print ($errors | last 5)
        false
    } else {
        true
    }
}

def interpolated-regex-check [file: string] {
    # A `$'`/`$"` string containing a regex group opener `(?P<`, `(?<`, or
    # `(?:` is always the subexpression bug — plain strings or
    # concatenation are the fix.
    # Comment lines are skipped: prose about the pattern (this file's own
    # docblock) is not an occurrence.
    let text = (open --raw $file)
    let hits = ($text | lines | enumerate | where {|it|
        ($it.item | str trim | str starts-with '#') == false and (
            # Backtick raw string: regex quotes and backslashes stay literal.
            $it.item | parse --regex `\$['"][^'"\n]*\(\?(?:P<|<|:)` | is-not-empty
        )
    })
    if ($hits | is-not-empty) {
        for h in $hits {
            print $"interpolated-regex FAILED: ($file):($h.index + 1) — regex group inside an interpolated string"
            print $"  ($h.item | str trim)"
        }
        false
    } else {
        true
    }
}

# Bare-paren-text check: inside an interpolated string ($'...' / $"...")
# EVERY (...) is a subexpression — literal prose parens like
# (fabro-1a41, guards investigation) PARSE as list syntax and explode at
# RUNTIME with 'Command ... not found' (two crashes on 2026-09-28: the
# workbench seed-ensure success print and the known-red yellow print; nu
# --ide-check cannot catch this class). A paren group containing a comma is
# list syntax and never a useful interpolation — flag it.
def interpolated-spans [line: string] {
    # Quote-aware LAZY spans: each interpolated string ends at its own
    # unescaped closing quote, so strings carrying embedded quotes
    # (`str join ', '`) no longer truncate the span before a prose paren
    # (the 2026-11-16 gap: `$"... (str join ', ') ... (ADR-0042)"` — the
    # old `[^"']*` span died at the join quote and (ADR-0042) escaped
    # both paren checks while the line exploded at runtime).
    # The dollar is spelled as a class ([$]) so this line never carries
    # the literal $-quote sequence the interpolated-regex scan keys on —
    # self-scan hygiene (the 2026-11-16 self-flag).
    $line | parse --regex `(?P<s>[$]"(?:[^"]|\\")*?"|[$]'(?:[^']|\\')*?')` | get s
}

def strip-quoted [s: string] {
    # quoted segments are DATA, never syntax — but ONLY the other quote
    # kind: the span carries its own delimiter pair, and stripping that
    # collapses the whole span to `$Q` (the 2026-11-16 second bug: every
    # group vanished and the lint stood green over the crash class). In
    # a $" span the embedded data quotes are single; in a $' span double.
    if ($s | str starts-with '$"') {
        $s | str replace -ar `'[^']*?'` 'Q'
    } else {
        $s | str replace -ar `"[^"]*?"` 'Q'
    }
}

def paren-comma-bare [line: string] {
    # examine ONLY the interpolated-string spans themselves ($'...' / $"..."):
    # record literals on the same line carry legitimate commas in braces, and
    # `str join ', '` carries its comma inside quotes inside a legitimate
    # subexpression — neither is bare text-paren list syntax
    let spans = (interpolated-spans $line)
    if ($spans | is-empty) { false } else {
        # escaped parens \(...\) are the CORRECT literal-paren idiom — neutralize them first
        ($spans | any {|s| (strip-quoted $s | str replace -ar `\\[()]` 'X' | parse --regex `\([^()]*,[^()]*\)` | is-not-empty) })
    }
}

# Prose-paren check (user directive 2026-10-28, the ~100th sighting: run
# 01M621RW4YPD, verify.nu:292 — `$"... (full crate suite: ...)"` executed
# `full` as a command): a paren group of THREE OR MORE bare tokens with NO
# expression sigil ($ " ' | ^ = anywhere inside is prose, not an
# interpolation — it dies at runtime with 'Command <first word> not found'.
# Two bare tokens stay legal (that is `(date now)`, `(path self)`, real
# no-arg calls); a sigil anywhere marks a real expression (`(total $n)`,
# `(if $x {...})`). Escaped \( groups are the literal idiom and pass.
# HYPHEN ARM (2026-11-09, the deploy-window rehearsal: host-release.nu
# `(one-time)` executed `one-time`): `-` in the sigil class masked EVERY
# hyphenated prose group — `(one-time)`, `(the fast-path fix)` — because a
# hyphen inside a word read as the minus operator. A hyphen BETWEEN word
# characters is never an operator: embedded hyphens are neutralized before
# the sigil check, and a no-sigil group carrying a hyphenated word is
# prose at ANY token count. DEF AWARENESS: a hyphenated word the file
# DEFINES as a command is a legitimate call, not prose (`(auth-token)` in
# retrofit-pilots, `(transcript-dir)` in check-transcript — both false
# positives of the naive rule); the def scan reads def/alias/extern names
# from the file itself. Commands arriving through `source`/`use` imports
# are not visible to it — assign an imported call to a variable before
# interpolating it.
def paren-prose-bare [line: string, defined: list<string>] {
    let spans = (interpolated-spans $line)
    if ($spans | is-empty) { false } else {
        ($spans | any {|s|
            # quoted segments are DATA (the `', '` of a str join) — strip
            # before the group scan so embedded quotes neither hide a
            # later prose paren nor fabricate one inside a legitimate
            # subexpression (the 2026-11-16 gap)
            let neutral = (strip-quoted $s | str replace -ar `\\[()]` 'X')
            let flat_groups = ($neutral | parse --regex `\(([^()]*)\)`)
            let stripped = ($neutral | str replace -ar `\([^()]*\)` 'X')
            let outer_groups = ($stripped | parse --regex `\(([^()]*)\)`)
            let groups = ($flat_groups | append $outer_groups)
            ($groups | any {|g|
                let inner = $g.capture0
                # embedded hyphens (word-hyphen-word) are not the minus
                # operator — neutralize them for the sigil check so only a
                # STANDALONE minus counts as an arithmetic sigil. Dot is the
                # neutral filler: it is not in the sigil class.
                let no_embedded = ($inner | str replace -ar `([a-zA-Z0-9])\-([a-zA-Z0-9])` '${1}.${2}')
                # hyphenated words NOT defined as commands in this file are
                # prose at any token count; a standalone minus (spaces
                # around it) never matches the word-hyphen-word shape
                let hyphens = ($inner | parse --regex `([a-zA-Z0-9]+-[a-zA-Z0-9]+)` | get capture0 | uniq)
                let prose_hyphen = ($hyphens | any {|w| $w not-in $defined })
                # an expression carries a sigil or an operator anywhere;
                # prose shells carry none. The X marker from stripping is
                # NOT in the class — it must not exempt the shell.
                let no_sigil = (($no_embedded | parse --regex "[$\"'|^=+*/%<>!-]" | is-not-empty) == false)
                # DEF-AWARENESS, the multi-hyphen fix (2026-11-16): a group
                # whose head names a file-defined command is a CALL with
                # arguments, whatever the token count — (diff-sort-key
                # 'lib/main.rs') was false-positived by the sub-capture
                # ("diff-sort" never equals the defined "diff-sort-key").
                # The name must be followed by a boundary (space or end),
                # else sort-key-ish would inherit sort-key's def.
                let starts_defined = ($defined | any {|d|
                    ($d != '') and (($inner == $d) or ($inner | str starts-with $"($d) "))
                })
                ($no_sigil and (not $starts_defined) and (
                    $prose_hyphen or (
                        # three or more whitespace-separated bare tokens
                        ($inner | split row ' ' | where {|t| ($t | str trim) != ''} | length) >= 3
                    )
                ))
            })
        })
    }
}

def bare-paren-check [file: string] {
    let text = (open --raw $file)
    # command names the file itself defines (def/alias/extern, flags and
    # quoted forms tolerated) — the def-awareness list of paren-prose-bare
    let defined = (
        $text | lines
        | where {|l| ($l | str trim) =~ `^(def|alias|extern)\b` }
        | each {|l| $l | parse --regex `^\s*(?:def|alias|extern)(?:\s+--\w+)*\s+"?([a-zA-Z0-9][a-zA-Z0-9-]*)"?` | get -o capture0 | default [] }
        | flatten
    )
    let hits = ($text | lines | enumerate | where {|it|
        (($it.item | str trim | str starts-with '#') == false) and (($it.item | str contains '$"') and ((paren-comma-bare $it.item) or (paren-prose-bare $it.item $defined)))
    })
    if ($hits | is-not-empty) {
        for h in $hits {
            print $"bare-paren FAILED: ($file):($h.index + 1) — paren group inside an interpolated string is text, not an expression; escape the parens or build by concatenation"
            print $"  ($h.item | str trim)"
        }
        false
    } else {
        true
    }
}

# Registration check (fabro-8b38): the gates execute smokes and fixture
# batteries ONLY when they are named in the battery runner's explicit
# lists (.fabro/scripts/battery-runner.nu — the ONE registry since
# fabro-eae5, called by both scripts/qualitygate.nu and the loop lane's
# loop-gate.nu), so a new battery that nobody registers is silently
# un-gated — the class that produced fabro-ac84 and, caught by this
# check's first run, tracker-guard-smoke.nu + the closeout smoke (both
# existed, both ran green, nothing executed them). Convention:
# *-smoke.nu belongs in the `smokes` list, *-fixtures.nu in
# `batteries`. Scripts that match a suffix but are not batteries go in
# the allow-list below with a reason.
const REGISTRATION_ALLOW = []

def registration-check [] {
    let registry = '.fabro/scripts/battery-runner.nu'
    if not (($registry | path exists)) {
        print $"registration FAILED: ($registry) is missing — the battery registry moved?"
        return false
    }
    let text = (open --raw $registry)
    let candidates = (
        script-paths
        | where {|f|
            let base = ($f | path basename)
            (($base | str ends-with '-smoke.nu') or ($base | str ends-with '-fixtures.nu')) and ($f not-in $REGISTRATION_ALLOW)
        }
    )
    # script-paths mixes absolute (glob without a ./ prefix) and relative
    # entries; normalize to repo-root-relative before matching qualitygate's
    # literal list entries.
    let root = $env.PWD
    let unregistered = (
        $candidates
        | where {|f| not ($text | str contains ($f | path relative-to $root)) }
    )
    if ($unregistered | is-empty) {
        print $"registration ok: ($candidates | length) smoke/fixture batteries all named in ($registry)"
        true
    } else {
        for f in $unregistered {
            let list = (if (($f | path basename) | str ends-with '-smoke.nu') { 'smokes' } else { 'batteries' })
            print $"registration FAILED: ($f | path relative-to ($env.PWD)) is not named in ($registry) — add it to the ($list) list"
        }
        false
    }
}

# NUL-byte check (fabro-40ba): a literal NUL in a script makes git treat the
# file as BINARY - no diff, no review, and `grep` prints 'binary file
# matches' instead of lines, so the rg-first reconnaissance this repo
# prescribes silently degrades on it. One battery carried a NUL for months
# (its fixture meant to write control bytes; the fix is an escape sequence:
# "\u{0}" in the source, never the raw byte).
def nul-byte-check [file: string] {
    # bytes index-of is the only reliable reader here: `each` over a binary
    # yields binary chunks and `into int` refuses more than 8 bytes, so a
    # byte-wise loop cannot see the NUL at all.
    let bytes = (open --raw $file | into binary)
    let at = ($bytes | bytes index-of 0x[00])
    if $at >= 0 {
        print $"nul-byte FAILED: ($file | path relative-to ($env.PWD)) contains a NUL byte at offset ($at) — write it as an escape sequence, never literally"
        false
    } else {
        true
    }
}

# Deprecated-command check (2026-10-16 incident): nu prints a parser
# deprecation warning for commands like `str downcase`, and that warning
# is fatal downstream — its quoted source snippet carries unbalanced
# braces, which makes the engine's routing-directive JSON scan nest the
# stage's real routing JSON inside a phantom object, so the stage fails
# `bad_output` (three Loop runs 01M52G6/01M52HXB/01M52KM9 went
# `workflow_error` over one `str downcase`). `nu --ide-check` and
# `nu-check` do not report deprecations, so this is a maintained ban
# list; every entry names its replacement. Incident-driven like the
# layers above.
const DEPRECATED_COMMANDS = [
    {bad: 'str downcase', good: 'str lowercase'}
    {bad: 'str upcase', good: 'str uppercase'}
]

def deprecated-command-check [file: string] {
    let text = (open --raw $file)
    mut green = true
    for entry in $DEPRECATED_COMMANDS {
        # Match command USE, not the quoted literals of this file's own
        # ban list: preceded by line start or whitespace, followed by
        # whitespace, `)` or `,`. Comment lines skipped.
        let hits = ($text | lines | enumerate | where {|it|
            (($it.item | str trim | str starts-with '#') == false) and ($it.item | parse --regex ('(?:^|\s)' + $entry.bad + '(?:\s|[),])') | is-not-empty)
        })
        if ($hits | is-not-empty) {
            let bad = $entry.bad
            let good = $entry.good
            for h in $hits {
                print $"deprecated FAILED: ($file):($h.index + 1) — '($bad)' is deprecated, use '($good)'; its parser warning breaks the routing-directive scan"
            }
            $green = false
        }
    }
    $green
}

def guard-wiring-check [] {
    # The trunk-branch guard's wiring pin (retro sprint 107, K2): the
    # guard reads the WORKING-TREE lefthook.yml, so a local edit that
    # deletes its hook block disarms it silently — the disarmed commit
    # never runs the guard itself (observed live 2026-12-04 in the bench
    # repo), so the tamper evidence lives HERE, in the sibling command
    # lefthook keeps running. Fail closed: a lefthook.yml without the
    # wired guard blocks every commit until restored or the removal is
    # made deliberately here too (a two-place change a review sees).
    let cfg = (open --raw lefthook.yml)
    if (not ($cfg | str contains 'trunk-branch:')) or (not ($cfg | str contains 'scripts/guards/trunk-branch.nu')) {
        print -e 'lint-nu: the trunk-branch guard is UNWIRED — lefthook.yml no longer carries the trunk-branch pre-commit block (a working-tree edit disarms the guard silently; retro sprint 107 K2). Restore it: git checkout HEAD -- lefthook.yml. Or remove it deliberately here AND in scripts/guards/trunk-branch.nu, stating the decision.'
        false
    } else {
        true
    }
}

def main [] {
    let scripts = (script-paths)
    if ($scripts | is-empty) {
        print 'lint-nu: no scripts found — scope broken'
        exit 2
    }
    print $"lint-nu: ($scripts | length) scripts"
    mut green = true
    for s in $scripts {
        if not (parse-check $s) { $green = false }
        if not (interpolated-regex-check $s) { $green = false }
        if not (bare-paren-check $s) { $green = false }
        if not (nul-byte-check $s) { $green = false }
        if not (deprecated-command-check $s) { $green = false }
    }
    if not (registration-check) { $green = false }
    if not (guard-wiring-check) { $green = false }
    if $green {
        print 'lint-nu: green'
    } else {
        print 'lint-nu: FAILED'
        exit 1
    }
}
