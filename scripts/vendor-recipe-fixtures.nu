#!/usr/bin/env nu
# Vendor recipe battery (denkhaus/work#1866): the `just vendor` recipe
# must hand scripts/vendor-sync.nu its flags as FLAGS, never as the
# message. The incident: `just vendor export sandbox-driver --dry-run`
# ran `nu scripts/vendor-sync.nu export sandbox-driver -m '--dry-run'`
# and pushed a real fork commit with the message `--dry-run`.
#
# Method — argv inspection through a recording shim, no fork is touched:
# the recipe runs with the repository justfile but a scratch working
# directory whose scripts/vendor-sync.nu is a shim that writes the argv
# it received (positional words, flags) to a record file. The battery
# reads that record; nothing is cloned, committed or pushed.
#
# Cases:
#   1. `export <name> --dry-run`                 -> --dry-run is a flag, no message
#   2. `export <name> 'msg' --dry-run`           -> the message verbatim, then the flag
#   3. `export <name> -m 'msg'`                  -> the option form, same message
#   4. `export <name> 'msg (with) # and spaces'` -> the work#1522 quoting survives
#   5. `status` / `import <name>`                -> verb and name pass through, no -m
#
# Proven RED first (recorded in the PR body): the pre-fix recipe restored,
# case 1 recorded message='--dry-run' and dry_run=false.
#
# Usage: nu scripts/vendor-recipe-fixtures.nu   (exit 0 = all pass)

const DIR = (path self | path dirname)
const JUSTFILE = ($DIR | path join '..' 'justfile')

# The shim: parses the export signature exactly like the real script and
# records what it got. A shim that took rest-args would not see the flag
# as a flag, which is the whole point of the inspection.
def shim-source []: nothing -> string {
    let save = '| save --force $env.VENDOR_SHIM_RECORD'
    [
        '#!/usr/bin/env nu'
        "def 'main export' [name: string, --message (-m): string = '', --dry-run] {"
        '    {verb: export, name: $name, message: $message, dry_run: $dry_run}'
        $"    ($save)"
        '}'
        $"def 'main status' [] { {verb: status, name: '', message: '', dry_run: false} ($save) }"
        $"def 'main import' [name: string] { {verb: import, name: $name, message: '', dry_run: false} ($save) }"
        'def main [...rest] { error make {msg: $"shim: unexpected argv: ($rest | to json --raw)"} }'
    ] | str join (char newline)
}

def fail [what: string]: nothing -> nothing {
    print -e $"vendor-recipe: RED — ($what)"
    exit 1
}

# Run the recipe in a scratch tree and return the shim's record.
def run-recipe [args: list<string>]: nothing -> record {
    let root = (mktemp -d -t 'vendor-recipe.XXXXXX' | str trim)
    mkdir ($root | path join 'scripts')
    shim-source | save --force ($root | path join 'scripts' 'vendor-sync.nu')
    let record = ($root | path join 'record.json')
    let run = (do {
        cd $root
        with-env {VENDOR_SHIM_RECORD: $record} { ^just --justfile $JUSTFILE --working-directory $root vendor ...$args }
    } | complete)
    if $run.exit_code != 0 {
        rm --recursive --force $root
        fail $"`just vendor ($args | str join ' ')` exited ($run.exit_code): ($run.stderr | str trim)"
    }
    if not ($record | path exists) {
        rm --recursive --force $root
        fail $"`just vendor ($args | str join ' ')` never reached the shim"
    }
    let parsed = (open --raw $record | from json)
    rm --recursive --force $root
    $parsed
}

def expect [got: record, want: record, what: string]: nothing -> nothing {
    if $got != $want {
        fail $"($what): got ($got | to json --raw), want ($want | to json --raw)"
    }
    print $"ok: ($what) -> ($got | to json --raw)"
}

def main [] {
    let plain = {verb: export, name: petri, message: '', dry_run: false}
    expect (run-recipe [export petri --dry-run]) ($plain | update dry_run true) 'export <name> --dry-run: the flag is a flag, not the message'
    expect (run-recipe [export petri 'Export petri: one (sync) # pass' --dry-run]) ($plain | update message 'Export petri: one (sync) # pass' | update dry_run true) 'export <name> <message> --dry-run: message then flag'
    expect (run-recipe [export petri -m 'sync-pass']) ($plain | update message 'sync-pass') 'export <name> -m <one-word-message>: the option form'
    expect (run-recipe [export petri 'Export petri: parens (x), # hash, spaces']) ($plain | update message 'Export petri: parens (x), # hash, spaces') 'export <name> <message>: work#1522 quoting survives'
    expect (run-recipe [status]) {verb: status, name: '', message: '', dry_run: false} 'status: verb only'
    expect (run-recipe [import petri]) {verb: import, name: petri, message: '', dry_run: false} 'import <name>: name passes through, no -m'
    print 'vendor-recipe: GREEN'
}
