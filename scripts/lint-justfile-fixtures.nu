#!/usr/bin/env nu
# lint-justfile fixture battery (denkhaus/work#1623): the justfile
# cannot-start gate must have teeth. This battery runs the REAL lint —
# no re-implementation — against throwaway justfiles in the system temp
# dir and pins both directions:
#   1. GREEN — a healthy justfile with everything the lint must strip
#      (interpolations incl. the inline-conditional form, @-prefixes, a
#      multi-line if block, a backslash continuation, a shebang recipe,
#      the documented dollar-dollar marker on a single-quoted line).
#   2. RED — the make-style dollar-dollar escape outside quotes (the PR
#      #201 incident), and the same inside single quotes WITHOUT the
#      marker (strict default).
#   3. RED — a recipe line with a shell syntax error, and a multi-line
#      block that never closes (the whole-body net).
#   4. the red names the line and the recipe.
#
#   nu scripts/lint-justfile-fixtures.nu

const LINT = (path self | path dirname | path join 'lint-justfile.nu')
# built by concatenation so this battery's own source never carries the
# banned sequence as a bare literal
const DD = '$' + '$'
const MARKER = '# justfile-lint: allow-' + '$' + '$'

def fail [what: string]: nothing -> nothing {
    print -e $"lint-justfile-fixtures: FAIL — ($what)"
    exit 1
}

def run-lint [file: string]: nothing -> any {
    do { ^nu $LINT $file } | complete
}

def expect [label: string, res: any, want_red: bool, must_contain: list<string>]: nothing -> nothing {
    if $want_red and $res.exit_code != 1 {
        fail $"($label): expected exit 1, got ($res.exit_code)"
    }
    if (not $want_red) and $res.exit_code != 0 {
        fail $"($label): expected exit 0, got ($res.exit_code): ($res.stdout | str trim)"
    }
    let out = ($res.stdout + $res.stderr)
    for needle in $must_contain {
        if not ($out | str contains $needle) {
            fail $"($label): output lacks '($needle)': ($out | str trim)"
        }
    }
    print $"ok: ($label)"
}

def main []: nothing -> nothing {
    let root = (^mktemp -d | str trim)
    let healthy = ($root | path join 'healthy')
    let make_dd = ($root | path join 'make-dd')
    let quoted_dd = ($root | path join 'quoted-dd')
    let syntax = ($root | path join 'syntax')
    let unclosed = ($root | path join 'unclosed')

    let green_body = [
        'set shell := ["bash", "-euo", "pipefail", "-c"]'
        ''
        'value := "x"'
        ''
        '# healthy: every just-only construct the lint strips'
        'healthy target="":'
        '    @echo start'
        '    nu scripts/run.nu {{ args }}'
        '    nu scripts/validate.nu {{ if target == "" { "" } else { target } }}'
        '    if [ -n "$HOME" ]; then'
        '      echo home'
        '    else'
        '      echo no-home'
        '    fi'
        '    grep -vE ' + "'" + '^denkhaus' + $DD + "'" + ' /dev/null ' + $MARKER
        '    for f in a b; do'
        '      echo $f'
        '    done'
        '    echo one \\'
        '    && echo two'
        ''
        '# a shebang recipe is parsed by the shebang shell, not the set shell'
        'scripted:'
        '    #!/usr/bin/env bash'
        '    echo "${x:-default}"'
    ] | str join "\n"
    ($green_body + "\n") | save --force $healthy

    let header = 'set shell := ["bash", "-c"]' + "\n"
    ($header + 'bad:' + "\n" + '    echo ' + $DD + 'HOME' + "\n") | save --force $make_dd
    ($header + 'bad:' + "\n" + '    grep x ' + "'" + 'a' + $DD + "'" + "\n") | save --force $quoted_dd
    ($header + 'broken:' + "\n" + '    echo "unterminated' + "\n" + '    echo fine' + "\n") | save --force $syntax
    ($header + 'dangling:' + "\n" + '    if true; then' + "\n" + '      echo never-closes' + "\n") | save --force $unclosed

    expect 'healthy justfile is green' (run-lint $healthy) false ['ok:']
    let red_dd = (run-lint $make_dd)
    expect 'make-style dollar-dollar is red' $red_dd true ['make-style dollar-dollar' ':3' 'bad']
    let red_quoted = (run-lint $quoted_dd)
    expect 'single-quoted dollar-dollar without the marker is red' $red_quoted true ['inside single quotes' $MARKER]
    let red_syntax = (run-lint $syntax)
    expect 'shell syntax error is red' $red_syntax true [':3' 'line does not parse' 'broken']
    let red_unclosed = (run-lint $unclosed)
    expect 'unclosed block is red through the whole-body net' $red_unclosed true ['body does not parse as a whole' 'dangling']

    rm -rf $root
    print 'lint-justfile-fixtures: green'
}
