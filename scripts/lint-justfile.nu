#!/usr/bin/env nu
# lint-justfile: the cannot-start gate for the justfile
# (denkhaus/work#1623).
#
# Born from the 2026-11-22 incident: a recipe landed parse-dead in PR
# #201 with make-style `$$` escaping. just is not make — it passes `$$`
# through untouched, the shell reads it as the PID, and the recipe died
# when first invoked, wedging a deploy window's bench gate. No gate saw
# it: lint-nu covers nu scripts only, and lefthook's justfile hook is a
# parse of the JUST syntax (`just --list`), never of the recipe SHELL.
#
# Two layers, both over recipe bodies only:
#   1. make-$$ check — every `$$` in a recipe body is a hard error.
#      Outside single quotes the shell expands it to the PID; inside
#      single quotes it is data (a grep anchor) and legitimate. Known
#      question: recipes that legitimately need a literal `$$` — the
#      only one today is the branch-sweep grep anchor. Such a line cites
#      the documented marker (a trailing shell comment reading
#      `justfile-lint: allow-$$`), which suspends the check for THAT line
#      only. The default stays strict: an unmarked `$$` is red whatever
#      its quoting.
#   2. shell parse — each recipe body line is parsed with `dash -n`
#      (bash -n where the recipe asks for bash), after stripping just's
#      own syntax: `{{ ... }}` interpolations, `@`-prefixes. `if`/`else`
#      and friends are SHELL and stay. Platform/conditional prefixes
#      (`build linux:`) live on the recipe header and never reach the
#      shell, so the header is not checked at all.
#
# Multi-line shell blocks (`if ... then` / `fi`, line continuations)
# cannot parse line by line, so the per-line check ignores lines that
# are block fragments, and the WHOLE recipe body is parsed once as the
# net: a block that does not close is red there.
#
# Which shell parses a recipe follows just: the `set shell := [...]`
# line, a per-recipe `#!` shebang, else just's default (sh -> dash).
# A shell this lint cannot parse-check (zsh, fish, ...) is reported and
# skipped, never silently green.
#
# Shell:   nu scripts/lint-justfile.nu [file]   (default: justfile)
# Wired:   lefthook.yml pre-commit (glob justfile) and
#          .fabro/scripts/battery-runner.nu lint. Fixture battery:
#          scripts/lint-justfile-fixtures.nu.
# Exit:    0 green, 1 any finding, 2 broken scope (no file / no recipes).

# The documented exemption marker for a legitimate literal `$$`. Built
# by concatenation so THIS file's own source never carries the sequence
# in a way a reader would mistake for the pattern it bans.
const MARKER = '# justfile-lint: allow-' + '$$'
# What an interpolation becomes before the shell sees the line.
const PLACEHOLDER = 'JUSTVALUE'
const POSIX_SHELLS = ['sh' 'dash' 'ash']
const PARSEABLE = ['dash' 'bash']
# First words of shell lines that only parse inside a block.
const BLOCK_OPENERS = ['if' 'then' 'elif' 'else' 'fi' 'for' 'while' 'until' 'do' 'done' 'case' 'esac' 'in' 'function' '{' '}' '(' ')' ';;']

def shell-bin [name: string]: nothing -> string {
    # `["bash", "-euo", "pipefail", "-c"]`, `/usr/bin/env bash`, `sh`:
    # normalize to the binary that parses (sh is dash on this line).
    let base = ($name | path basename)
    if $base == 'env' { 'bash' } else if $base in $POSIX_SHELLS { 'dash' } else { $base }
}

def default-shell [lines: list<string>]: nothing -> string {
    # just's default interpreter is sh; `set shell := ["bash", ...]`
    # overrides it for every recipe without its own shebang.
    let set_lines = ($lines | where {|l| $l =~ '^\s*set\s+shell\s*:=\s*[\[' + "'" + '"]' })
    if ($set_lines | is-empty) {
        'dash'
    } else {
        let first = ($set_lines | first | parse --regex `^\s*set\s+shell\s*:=\s*[\[]"([^"]+)"` | get -o capture0 | default [])
        if ($first | is-empty) { 'dash' } else { shell-bin ($first | first) }
    }
}

# `{{ ... }}` with ONE nesting level of braces inside (just's inline
# conditionals: `{{ if target == "" { "" } else { target } }}`). A
# non-greedy `.*?` would stop at the first `}}` and hand the rest of
# the expression to the shell as garbage.
const INTERP = '\{\{(?:[^{}]|\{[^{}]*\})*\}\}'

def unbalanced-interp [line: string]: nothing -> bool {
    # an opener without a closer on the same line cannot be stripped
    # safely — red, the line would reach the shell with raw braces
    let openers = ($line | parse --regex `\{\{` | length)
    let closed = ($line | parse --regex $INTERP | length)
    ($openers > $closed)
}

def strip-just-syntax [text: string]: nothing -> string {
    let no_interp = ($text | str replace -ar $INTERP $PLACEHOLDER)
    # the @-prefix (quiet line) is just's, the rest of the line is shell
    $no_interp | str replace -ar '^@\s?' ''
}

def find-dollar-dollar [line: string]: nothing -> list<bool> {
    # one entry per `$$` occurrence: true when it sits OUTSIDE single
    # quotes (the shell expands it to the PID), false when it is data.
    mut outside = true
    mut hits = []
    let chars = ($line | split chars)
    mut i = 0
    while $i < ($chars | length) {
        let c = ($chars | get $i)
        if $c == "'" {
            $outside = not $outside
        } else if ($c == '$' and $i + 1 < ($chars | length) and ($chars | get ($i + 1)) == '$') {
            $hits = ($hits | append $outside)
            $i = $i + 1
        }
        $i = $i + 1
    }
    $hits
}

def is-comment [text: string]: nothing -> bool {
    $text | str starts-with '#'
}

def join-continuations [body: list<any>]: nothing -> list<any> {
    # a line ending in a backslash continues on the next line: one
    # logical line, numbered by its first physical line
    mut out = []
    mut acc = ''
    mut start_no = 0
    for row in $body {
        if $acc == '' { $start_no = $row.no }
        $acc = (if $acc == '' { $row.text } else { $acc + ' ' + $row.text })
        if not ($acc | str ends-with '\') {
            $out = ($out | append {text: $acc, no: $start_no})
            $acc = ''
        }
    }
    if $acc != '' { $out = ($out | append {text: $acc, no: $start_no}) }
    $out
}

def block-fragment [text: string]: nothing -> bool {
    # lines that only parse inside a block: openers/closers, and lines
    # that hand over to the next line
    let words = ($text | split row ' ' | where {|w| $w != '' })
    if ($words | is-empty) { return true }
    let first = ($words | first | str replace -r '[;&]+$' '')
    let last = ($words | last)
    let hands_over = (['{' '(' '|' '&' '\'] | any {|e| $last | str ends-with $e })
    ($first in $BLOCK_OPENERS) or ($last in $BLOCK_OPENERS) or $hands_over
}

def parses [shell: string, code: string]: nothing -> bool {
    let res = (do { $code | run-external $shell '-n' } | complete)
    $res.exit_code == 0
}

def parse-recipe [file: string, name: string, body: list<any>, fallback_shell: string]: nothing -> list<string> {
    mut findings = []
    let first_text = ($body | first | get text)
    # a per-recipe shebang selects the interpreter (just writes the body
    # to a file and runs it); the shebang line itself is not shell
    let has_shebang = ($first_text | str starts-with '#!')
    let rows = (if $has_shebang { $body | skip 1 } else { $body })
    let shell = (if $has_shebang {
        shell-bin ($first_text | str replace -r '^#!\s*' '' | split row ' ' | first)
    } else {
        $fallback_shell
    })

    # layer 1 + strip, per logical line
    mut code_rows = []
    for row in (join-continuations $rows) {
        let text = $row.text
        if $text == '' or (is-comment $text) { continue }
        if not ($text | str contains $MARKER) {
            let hits = (find-dollar-dollar $text)
            for unquoted in $hits {
                $findings = ($findings | append (
                    if $unquoted {
                        'FAIL: ' + $file + ':' + ($row.no | into string) + ' — make-style dollar-dollar in recipe ' + $name + ': just passes it through and the shell reads it as the PID'
                    } else {
                        'FAIL: ' + $file + ':' + ($row.no | into string) + ' — dollar-dollar inside single quotes in recipe ' + $name + ' is a literal only by intent; if intended, cite the marker ' + $MARKER + ' on the line'
                    }
                ))
            }
        }
        if (unbalanced-interp $text) {
            $findings = ($findings | append ('FAIL: ' + $file + ':' + ($row.no | into string) + ' — unterminated interpolation in recipe ' + $name))
            continue
        }
        $code_rows = ($code_rows | append {text: (strip-just-syntax $text), no: $row.no})
    }
    if ($code_rows | is-empty) { return $findings }

    if not ($shell in $PARSEABLE) {
        print $"note: ($file) recipe '($name)' runs under '($shell)' — no parse check for that shell"
        return $findings
    }

    # layer 2a: each line on its own
    for row in $code_rows {
        if not (parses $shell $row.text) and not (block-fragment $row.text) {
            let res = (do { $row.text | run-external $shell '-n' } | complete)
            $findings = ($findings | append ($"FAIL: ($file):($row.no) — recipe '($name)' line does not parse under ($shell): ($row.text)" + "\n      " + ($res.stderr | str trim | lines | last)))
        }
    }
    # layer 2b: the whole body — the net for multi-line blocks
    let whole = ($code_rows | get text | str join "\n")
    if not (parses $shell $whole) {
        let res = (do { $whole | run-external $shell '-n' } | complete)
        # bash/dash report the line inside the body; map it back to the file
        let detail = ($res.stderr | str trim | lines | last)
        let at = ($detail | parse --regex 'line (\d+)' | get -o capture0 | default [])
        let where = (if ($at | is-empty) { $file } else {
            let idx = (($at | first | into int) - 1)
            let hit = ($code_rows | get -o $idx | default null)
            if $hit == null { $file } else { $file + ':' + ($hit.no | into string) }
        })
        $findings = ($findings | append ("FAIL: " + $where + " — recipe '" + $name + "' body does not parse as a whole under " + $shell + "\n      " + $detail))
    }
    $findings
}

# Recipe bodies of a justfile: {name, body: [{text, no}]} in file order.
# A header is a non-indented, non-blank, non-comment line that is none
# of just's other top-level forms (set/export/import/mod/use, an
# attribute `[...]`/`@...`, an assignment `x := ...`) — i.e. a recipe
# name with optional parameters and dependencies before its `:`.
def recipes-in [lines: list<string>]: nothing -> list<any> {
    mut recipes = []
    mut name = ''
    mut body = []
    for it in ($lines | enumerate) {
        let line = $it.item
        let indented = ($line =~ '^\s')
        let blank = (($line | str trim) == '')
        if not $indented {
            if $name != '' and ($body | is-not-empty) {
                $recipes = ($recipes | append {name: $name, body: $body})
            }
            $name = ''
            $body = []
            let t = ($line | str trim)
            let is_header = (
                not $blank
                and not (is-comment $t)
                and not ($t | str starts-with '[')
                and not ($t | str starts-with '@')
                and not ($t =~ '^(set|export|import|mod|use|alias)\s')
                and not ($t =~ '^[A-Za-z_][A-Za-z0-9_-]*\s*:=')
                and ($t | str contains ':')
            )
            if $is_header { $name = ($t | split row ' ' | first | str trim -c ':') }
        } else if $name != '' and not $blank {
            $body = ($body | append {text: ($line | str trim), no: ($it.index + 1)})
        }
    }
    if $name != '' and ($body | is-not-empty) {
        $recipes = ($recipes | append {name: $name, body: $body})
    }
    $recipes
}

def main [file: string = 'justfile']: nothing -> nothing {
    if not ($file | path exists) {
        print $"lint-justfile: ($file) not found — scope broken"
        exit 2
    }
    let lines = (open --raw $file | lines)
    let recipes = (recipes-in $lines)
    if ($recipes | is-empty) {
        print $"lint-justfile: no recipes found in ($file) — scope broken"
        exit 2
    }
    let shell = (default-shell $lines)
    print $"lint-justfile: ($file) — ($recipes | length) recipes, default shell ($shell)"
    mut findings = []
    for r in $recipes {
        $findings = ($findings | append (parse-recipe $file $r.name $r.body $shell))
    }
    let body_lines = ($recipes | get body | each {|b| $b | length } | math sum)
    if ($findings | is-empty) {
        print $"ok: ($file) — ($recipes | length) recipes, ($body_lines) body lines: no make-style dollar-dollar escape, every recipe parses"
    } else {
        for f in $findings { print $f }
        print $"lint-justfile: FAILED — ($findings | length) finding\(s\)"
        exit 1
    }
}
