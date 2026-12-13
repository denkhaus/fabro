#!/usr/bin/env nu
# api-mock-sync fixture battery (denkhaus/work#1773): the sibling-field
# grep gate for OpenAPI required-field changes must have teeth.
#
# Cases (each over its own scratch dir; the lint runs through its
# --base-spec / --search-root fixture seams, plus one full git-mode arm
# with a committed base and a dirty worktree spec):
#   1. added required field, mock builder updated        -> green, in sync
#   2. added required field, sibling mock misses it       -> RED, names
#      the file (the run-01M8KS3S6FZHBY8E49ME7AXED0 incident shape:
#      uncheckedParts missed fabro-cli's close_response_json)
#   3. removed required field, mock still carries it      -> RED, stale
#   4. no required-field delta                            -> green no-op
#   5. distinctive sibling: a bystander file sharing only the common
#      property 'id' is never flagged; the schema's own mock is
#                                                         -> RED, offender only
#   6. brand-new schema in head                           -> green advisory
#   7. git mode: committed base + dirty worktree spec, default base
#      resolution through the verification commons         -> RED
#
# Usage: nu scripts/api-mock-sync-fixtures.nu   (exit 0 = all pass)

const DIR = (path self | path dirname)
const LINT = ($DIR | path join 'lint-api-mock-sync.nu')

def fail [what: string]: nothing -> nothing {
    print -e $"api-mock-sync-fixtures: RED — ($what)"
    exit 1
}

def write [path: string, content: string]: nothing -> nothing {
    $content | save --force $path
}

# One indented schema block (required list + string properties).
def schema-block [name: string, required: list<string>, props: list<string>]: nothing -> string {
    let nl = (char newline)
    let req = ($required | each {|r| $"        - ($r)"} | str join $nl)
    let prp = ($props | each {|p| $"        ($p): {type: string}"} | str join $nl)
    let head = ('    ' + $name + ':' + $nl + '      type: object' + $nl + '      required:' + $nl)
    let mid = ($req + $nl + '      properties:' + $nl)
    $head + $mid + $prp + $nl
}

def spec [blocks: list<string>]: nothing -> string {
    let nl = (char newline)
    let head = ('openapi: 3.1.0' + $nl + 'components:' + $nl + '  schemas:' + $nl)
    $head + ($blocks | str join $nl)
}

def run-lint [base_spec: string, spec_path: string, root: string]: nothing -> record {
    do { ^nu $LINT --base-spec $base_spec --spec $spec_path --search-root $root --glob '*.rs' } | complete
}

def expect [
    case: string
    res: record
    want_code: int
    want_tokens: list<string>
    no_tokens: list<string>
]: nothing -> nothing {
    if $res.exit_code != $want_code {
        print ($res.stdout + $res.stderr)
        fail $"case '($case)': exit ($res.exit_code), wanted ($want_code)"
    }
    let out = ($res.stdout + $res.stderr)
    for t in $want_tokens {
        if (not ($out | str contains $t)) {
            print $out
            fail $"case '($case)': output lacks '($t)'"
        }
    }
    for t in $no_tokens {
        if ($out | str contains $t) {
            print $out
            fail $"case '($case)': output must not mention '($t)'"
        }
    }
    print $"api-mock-sync-fixtures: PASS '($case)'"
}

def main [] {
    let root = (mktemp -d)
    let c1 = ($root | path join 'c1')
    let c2 = ($root | path join 'c2')
    let c3 = ($root | path join 'c3')
    let c4 = ($root | path join 'c4')
    let c5 = ($root | path join 'c5')
    let c6 = ($root | path join 'c6')
    for d in [$c1 $c2 $c3 $c4 $c5 $c6] { mkdir $d }

    let base_y = (spec [(schema-block 'WorkItemCloseResponse' [item residualRadius] [item residualRadius overriddenRadius])])
    let head_y = (spec [(schema-block 'WorkItemCloseResponse' [item residualRadius uncheckedParts] [item residualRadius overriddenRadius uncheckedParts])])

    # 1. added field, mock builder updated -> green
    write ($c1 | path join 'base.yaml') $base_y
    write ($c1 | path join 'head.yaml') $head_y
    write ($c1 | path join 'mock.rs') 'fn close_response_json() { json!({"residualRadius": [], "uncheckedParts": []}) }'
    expect 'added-field-in-sync' (run-lint ($c1 | path join 'base.yaml') ($c1 | path join 'head.yaml') $c1) 0 ['in sync'] []

    # 2. added field, sibling mock misses it -> RED naming the file
    write ($c2 | path join 'base.yaml') $base_y
    write ($c2 | path join 'head.yaml') $head_y
    write ($c2 | path join 'work.rs') 'fn close_response_json() { json!({"residualRadius": []}) }'
    expect 'added-field-missed' (run-lint ($c2 | path join 'base.yaml') ($c2 | path join 'head.yaml') $c2) 1 ['uncheckedParts' 'residualRadius' 'work.rs'] []

    # 3. removed field, mock still carries it -> RED stale
    let base3 = (spec [(schema-block 'WorkItemCloseResponse' [item residualRadius uncheckedParts] [item residualRadius uncheckedParts])])
    write ($c3 | path join 'base.yaml') $base3
    write ($c3 | path join 'head.yaml') $base_y
    write ($c3 | path join 'mock.rs') 'fn close_response_json() { json!({"residualRadius": [], "uncheckedParts": []}) }'
    expect 'removed-field-stale' (run-lint ($c3 | path join 'base.yaml') ($c3 | path join 'head.yaml') $c3) 1 ['uncheckedParts' 'mock.rs'] []

    # 4. no required-field delta -> green no-op
    write ($c4 | path join 'base.yaml') $base_y
    write ($c4 | path join 'head.yaml') $base_y
    write ($c4 | path join 'mock.rs') 'fn close_response_json() { json!({"residualRadius": []}) }'
    expect 'no-delta' (run-lint ($c4 | path join 'base.yaml') ($c4 | path join 'head.yaml') $c4) 0 ['no required-field changes'] []

    # 5. distinctive sibling: bystander sharing only 'id' never flagged
    let base5 = (spec [(schema-block 'RunQueueSnapshot' [id zetaRadius] [id zetaRadius])])
    let head5 = (spec [(schema-block 'RunQueueSnapshot' [id zetaRadius alphaParts] [id zetaRadius alphaParts])])
    write ($c5 | path join 'base.yaml') $base5
    write ($c5 | path join 'head.yaml') $head5
    write ($c5 | path join 'offender.rs') 'fn snapshot_json() { json!({"id": 1, "zetaRadius": 2}) }'
    write ($c5 | path join 'bystander.rs') 'fn other_mock() { json!({"id": 1}) }'
    expect 'distinctive-sibling' (run-lint ($c5 | path join 'base.yaml') ($c5 | path join 'head.yaml') $c5) 1 ['offender.rs' 'alphaParts'] ['bystander']

    # 6. brand-new schema in head -> green advisory skip, EVEN when a
    #    bystander file mentions one of the new schema's property names
    #    (the work#2081 false-positive shape: RunResolveResponse's
    #    `terminal_status` collided with the codebase's own status
    #    vocabulary — a new schema has no prior mock builders to sync)
    let head6 = (spec [
        (schema-block 'WorkItemCloseResponse' [item residualRadius] [item residualRadius overriddenRadius])
        (schema-block 'RunQueueSnapshot' [name depth] [name depth])
    ])
    write ($c6 | path join 'base.yaml') $base_y
    write ($c6 | path join 'head.yaml') $head6
    write ($c6 | path join 'bystander.rs') 'fn status_vocabulary() { let terminal_status = 1; let depth = 2; }'
    expect 'new-schema' (run-lint ($c6 | path join 'base.yaml') ($c6 | path join 'head.yaml') $c6) 0 ['SKIPPED' 'new in the head spec'] ['bystander.rs']

    # 7. git mode: committed base, dirty worktree spec, default base
    # resolution (run-base origin-missing arm -> HEAD).
    let g = ($root | path join 'g7')
    mkdir $g
    do { ^git -C $g init --quiet } | complete | ignore
    write ($g | path join 'spec.yaml') $base_y
    write ($g | path join 'mock.rs') 'fn close_response_json() { json!({"residualRadius": []}) }'
    do { ^git -C $g add . } | complete | ignore
    do { ^git -C $g -c user.name=fixture -c user.email=fixture@example.invalid commit --quiet -m base } | complete | ignore
    write ($g | path join 'spec.yaml') $head_y
    let here = $env.PWD
    cd $g
    let res = (do { ^nu $LINT --spec spec.yaml } | complete)
    cd $here
    expect 'git-mode-default-base' $res 1 ['uncheckedParts' 'mock.rs'] []

    # 8. the snake_case collision class (denkhaus/work#2170): a
    #    bystander whose CODE shares the sibling's bare identifier — or
    #    carries the name as a quoted NON-wire string (the workflow
    #    title `RunGraph::new("run_channel")` shape) — is never a mock
    #    builder: the quoted-key-with-colon grep skips both, the lint
    #    stays green ("never invents work").
    let base8 = (spec [(schema-block 'ServerNamespace' [run_channel scheduler] [run_channel scheduler flow_plane])])
    let head8 = (spec [(schema-block 'ServerNamespace' [run_channel scheduler flow_plane] [run_channel scheduler flow_plane])])
    write ($c6 | path join 'base8.yaml') $base8
    write ($c6 | path join 'head8.yaml') $head8
    write ($c6 | path join 'run_channel_module.rs') 'pub mod run_channel { pub struct RunChannel; } fn spawn_run_channel() { let scheduler = 1; RunGraph::new("run_channel"); }'
    expect 'snake-case-code-collision' (run-lint ($c6 | path join 'base8.yaml') ($c6 | path join 'head8.yaml') $c6) 0 ['no file mentions any sibling property'] ['run_channel_module.rs']

    # 9. the shared-key class (denkhaus/work#2170): a schema whose EVERY
    #    sibling names a property of another schema has no distinctive
    #    sibling — a bystander sharing the key with a DIFFERENT schema's
    #    own mock is never flagged; the lint hands the grep to the human
    #    (AGENTS.md) and stays green.
    let base9 = (spec [
        (schema-block 'ServerNamespace' [artifacts scheduler] [artifacts scheduler flow_plane])
        (schema-block 'RunSpec' [artifacts scheduler include] [artifacts scheduler include])
    ])
    let head9 = (spec [
        (schema-block 'ServerNamespace' [artifacts scheduler flow_plane] [artifacts scheduler flow_plane])
        (schema-block 'RunSpec' [artifacts scheduler include] [artifacts scheduler include])
    ])
    write ($c6 | path join 'base9.yaml') $base9
    write ($c6 | path join 'head9.yaml') $head9
    write ($c6 | path join 'run_spec_mock.rs') 'fn inspect_json() { json!({"artifacts": {"include": []}, "scheduler": {}}) }'
    expect 'shared-key-sibling' (run-lint ($c6 | path join 'base9.yaml') ($c6 | path join 'head9.yaml') $c6) 0 ['no identifier-safe sibling property'] ['run_spec_mock.rs']

    rm -rf $root
    print 'api-mock-sync-fixtures: all cases green'
}
