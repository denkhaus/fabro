//! The workflow graph as written, read through Petri's DOT parser.
//!
//! Petri admits and runs every workflow. Fabro's platform reads the DOT only
//! to learn a workflow's shape (its name, goal, node and edge counts) and the
//! files it names through a fixed attribute vocabulary: `import`,
//! `stack.child_workflow`, `@`-prefixed `prompt`, `output_schema` and `goal`
//! values, and the file tokens a command node's `script` names. The bundler
//! also scans the inline templates for includes: a non-`@` goal or prompt,
//! and the entrypoint's `model_stylesheet`.
//!
//! File references are static. They may not contain template syntax, because
//! they resolve before any template renders. [`WorkflowGraph::references`] is
//! the one walker over that vocabulary: the manifest bundler and the
//! workflow-version store both consume it, so a new reference-bearing
//! attribute is added here once.
//!
//! This crate and `fabro-petri` are the two places Fabro imports Petri. It
//! stays small so the bundler and the version store read a graph without
//! pulling the engine in, and so `fabro-graphviz` can re-emit Fabro DOT for
//! Graphviz without a parser of its own.

mod graphviz;

use std::fmt;

use fabro_template::{StaticReferenceError, validate_static_reference};
use fabro_types::ReferenceKind;
pub use graphviz::normalize_for_graphviz;
use petri_frontend_attractor::dot;
use petri_frontend_attractor::model::{self, AttrValue, NodeDecl, Workflow};

/// A DOT text Petri's parser refused: the first problem it found, with the
/// position Petri reported.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub struct ParseError {
    /// Petri's diagnostic code, such as `dot.syntax` or
    /// `unsupported.dot.html_string`.
    pub code:    String,
    pub message: String,
    /// What to write instead, when Petri offers one.
    pub hint:    Option<String>,
    /// The file the text was parsed as.
    pub file:    String,
    /// One-based; zero when the problem has no position.
    pub line:    u32,
    /// One-based; zero when the problem has no position.
    pub column:  u32,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.file)?;
        if self.line > 0 {
            write!(f, ":{}:{}", self.line, self.column)?;
        }
        write!(f, ": {}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " ({hint})")?;
        }
        Ok(())
    }
}

/// Whether the walked graph is the workflow's entrypoint or was reached
/// through an `import` or `stack.child_workflow` reference.
///
/// Position-dependent reference semantics (today: `model_stylesheet` is a
/// template root only on the entrypoint, because an imported stylesheet is
/// ignored at run time) live in the walker, so every consumer applies the
/// same rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphPosition {
    Entrypoint,
    Imported,
}

/// What one reference in a workflow graph points at.
///
/// `@` prefixes are already stripped from file references. Inline variants
/// carry template content the consumer feeds to template-dependency
/// discovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphReferenceKind<'graph> {
    /// `graph [goal="@<reference>"]`.
    GoalFile { reference: &'graph str },
    /// A non-`@` graph `goal`: inline template content.
    GoalInline { content: &'graph str },
    /// The entrypoint graph's inline `model_stylesheet` template content.
    ModelStylesheetInline { content: &'graph str },
    /// `node [import="<reference>"]`: another graph file to walk.
    Import { reference: &'graph str },
    /// `node [stack.child_workflow="<reference>"]`.
    ChildWorkflow { reference: &'graph str },
    /// `node [<key>="@<reference>"]` for the file-inlined attributes
    /// `prompt` and `output_schema`.
    FileInline {
        key:       &'graph str,
        reference: &'graph str,
    },
    /// A non-`@` node prompt: inline template content.
    InlinePrompt { content: &'graph str },
    /// A command-position token in a command node's `script` attribute:
    /// the word the shell runs — the first word of the script or the first
    /// after a separator. The command must exist when the run starts, so it
    /// is a mandatory package file reference. Unlike every other file
    /// reference, script tokens anchor at the workflow package root, not at
    /// the graph's directory: the command runs in the run checkout, so its
    /// file tokens are package-root-relative (ADR-0008's unit — the script
    /// rides the version it belongs to, denkhaus/work#1356).
    Script { reference: &'graph str },
    /// An argument-position token in a `script` that is shaped like a
    /// package path. It is a file reference only when the package carries
    /// the file at collection time; otherwise it is a path the script
    /// creates, tests or otherwise touches at run time (a runtime path).
    ScriptArgument { reference: &'graph str },
}

impl<'graph> GraphReferenceKind<'graph> {
    /// The file this reference names and the kind it is validated as;
    /// `None` for inline template content.
    #[must_use]
    pub fn file_reference(&self) -> Option<(&'graph str, ReferenceKind)> {
        match *self {
            Self::GoalFile { reference } => Some((reference, ReferenceKind::GraphGoalFile)),
            Self::Import { reference } => Some((reference, ReferenceKind::Import)),
            Self::ChildWorkflow { reference } => Some((reference, ReferenceKind::ChildWorkflow)),
            Self::FileInline { reference, .. } => Some((reference, ReferenceKind::FileInline)),
            Self::Script { reference } | Self::ScriptArgument { reference } => {
                Some((reference, ReferenceKind::ScriptFile))
            }
            Self::GoalInline { .. }
            | Self::ModelStylesheetInline { .. }
            | Self::InlinePrompt { .. } => None,
        }
    }
}

/// One file reference or inline template found in a workflow graph, with
/// where it was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphReference<'graph> {
    pub kind:   GraphReferenceKind<'graph>,
    /// The node the reference sits on; `None` for a graph attribute.
    pub node:   Option<&'graph str>,
    /// The position of the attribute key, one-based.
    pub line:   u32,
    pub column: u32,
}

/// A parsed workflow graph: Petri's semantic model of the DOT, with node and
/// edge defaults applied, subgraphs flattened and edge chains expanded.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowGraph {
    workflow: Workflow,
}

impl WorkflowGraph {
    /// Parse `text` as the workflow file `file`, which positions and the
    /// error name.
    pub fn parse(file: &str, text: &str) -> Result<Self, ParseError> {
        let dot = dot::parse(file, text).map_err(|diagnostic| ParseError {
            code:    diagnostic.code.to_string(),
            message: diagnostic.message,
            hint:    diagnostic.hint,
            file:    diagnostic.span.file.to_string(),
            line:    diagnostic.span.line,
            column:  diagnostic.span.column,
        })?;
        Ok(Self {
            workflow: model::build(&dot),
        })
    }

    /// The `digraph` name; empty when the graph has none.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.workflow.name
    }

    /// The graph `goal` attribute as written, `@` prefix included, when it
    /// is a string.
    #[must_use]
    pub fn goal(&self) -> Option<&str> {
        self.graph_str("goal")
    }

    /// The graph `model_stylesheet` attribute, when it is a string.
    #[must_use]
    pub fn model_stylesheet(&self) -> Option<&str> {
        self.graph_str("model_stylesheet")
    }

    /// Every node, declared or named only by an edge.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.workflow.nodes.len()
    }

    /// Every edge, with chains expanded.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.workflow.edges.len()
    }

    /// Every declared node's id, in declaration order.
    pub fn node_ids(&self) -> impl Iterator<Item = &str> {
        self.workflow.nodes.iter().map(|node| node.id.as_str())
    }

    /// A node's attribute as written (`text` semantics: any scalar reads
    /// as its text), absent when the node is unknown or the attribute is
    /// not set.
    #[must_use]
    pub fn node_attr(&self, node: &str, key: &str) -> Option<String> {
        self.workflow
            .nodes
            .iter()
            .find(|declared| declared.id == node)
            .and_then(|declared| declared.attrs.text(key))
    }

    /// Every expanded edge as `(from, to)`, in declaration order.
    pub fn edge_pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.workflow
            .edges
            .iter()
            .map(|edge| (edge.from.as_str(), edge.to.as_str()))
    }

    fn graph_str(&self, key: &str) -> Option<&str> {
        self.workflow
            .attrs
            .get(key)
            .and_then(|attr| attr.value.as_str())
    }

    /// Every static file reference and inline template in this graph, in
    /// declaration order, each file reference checked to be template-free.
    ///
    /// The walk covers this graph alone; recursing into `Import` targets and
    /// resolving references against a file source are the consumer's job.
    /// `position` says whether this graph is the workflow entrypoint, which
    /// gates the position-dependent references.
    pub fn references(
        &self,
        position: GraphPosition,
    ) -> Result<Vec<GraphReference<'_>>, StaticReferenceError> {
        let mut found = Vec::new();

        if let Some(goal) = self.workflow.attrs.get("goal") {
            if let Some(goal_text) = goal.value.as_str().filter(|goal| !goal.is_empty()) {
                let kind = if let Some(reference) = goal_text.strip_prefix('@') {
                    validate_static_reference(reference, ReferenceKind::GraphGoalFile)?;
                    GraphReferenceKind::GoalFile { reference }
                } else {
                    GraphReferenceKind::GoalInline { content: goal_text }
                };
                found.push(GraphReference {
                    kind,
                    node: None,
                    line: goal.span.line,
                    column: goal.span.column,
                });
            }
        }

        if position == GraphPosition::Entrypoint {
            if let Some(stylesheet) = self.workflow.attrs.get("model_stylesheet") {
                if let Some(content) = stylesheet.value.as_str().filter(|css| !css.is_empty()) {
                    found.push(GraphReference {
                        kind:   GraphReferenceKind::ModelStylesheetInline { content },
                        node:   None,
                        line:   stylesheet.span.line,
                        column: stylesheet.span.column,
                    });
                }
            }
        }

        for node in &self.workflow.nodes {
            node_references(node, &mut found)?;
        }
        Ok(found)
    }
}

fn node_references<'graph>(
    node: &'graph NodeDecl,
    found: &mut Vec<GraphReference<'graph>>,
) -> Result<(), StaticReferenceError> {
    for (key, attr) in node.attrs.iter() {
        let key: &str = key;
        let AttrValue::Str(value) = &attr.value else {
            continue;
        };
        if key == "script" {
            collect_script_references(node, value, attr.span.line, attr.span.column, found);
            continue;
        }
        let kind = match key {
            "import" => GraphReferenceKind::Import { reference: value },
            "stack.child_workflow" => GraphReferenceKind::ChildWorkflow { reference: value },
            "prompt" | "output_schema" => match value.strip_prefix('@') {
                Some(reference) => GraphReferenceKind::FileInline { key, reference },
                None => continue,
            },
            _ => continue,
        };
        if let Some((reference, reference_kind)) = kind.file_reference() {
            validate_static_reference(reference, reference_kind)?;
        }
        found.push(GraphReference {
            kind,
            node: Some(&node.id),
            line: attr.span.line,
            column: attr.span.column,
        });
    }

    if let Some(prompt) = node.attrs.get("prompt") {
        if let Some(content) = prompt
            .value
            .as_str()
            .filter(|prompt| !prompt.starts_with('@'))
        {
            found.push(GraphReference {
                kind:   GraphReferenceKind::InlinePrompt { content },
                node:   Some(&node.id),
                line:   prompt.span.line,
                column: prompt.span.column,
            });
        }
    }
    Ok(())
}

/// Characters that mark a `script` word as shell syntax rather than a
/// package-root file reference: expansion, globbing, comments, assignments,
/// URL schemes, and drive letters. Separators, redirection and quoting are
/// read by [`script_words`], which never hands out a word carrying them.
const SCRIPT_TOKEN_DENYLIST: &[char] = &[
    '{', '}', '[', ']', '*', '?', '$', '`', '\\', '#', '=', ':', '~', '%',
];

/// Words that may precede the command without being it: shell keywords,
/// wrappers that run the command given to them, and the reserved punctuation
/// of a brace group. A path after one of these is still in command position.
const SCRIPT_COMMAND_PREFIXES: &[&str] = &[
    "!", "{", "}", "[", "[[", "if", "then", "else", "elif", "while", "until", "do", "time", "exec",
    "env", "sudo", "builtin", "command", "nohup",
];

/// Where a word of a script sits in the shell's grammar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WordPosition {
    /// The word the shell runs: first in the script or first after a
    /// separator (`;`, `&&`, `||`, `|`, a newline, a subshell's parentheses).
    Command,
    /// Anything else: an option, an argument, or a redirection target.
    Argument,
}

/// One whitespace-separated word of a script, quotes stripped.
struct ScriptWord {
    text:     String,
    position: WordPosition,
    /// Byte offset of the word's first character in the script.
    offset:   usize,
}

/// Whether a command-position word is a variable assignment (`NAME=value`),
/// which precedes the command without being it.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
            && !name.starts_with(|character: char| character.is_ascii_digit())
    })
}

/// Read a script as a shell command line: its words with quotes stripped and
/// the position each sits in.
///
/// A script is a command, not a path, so this is a line reader, not a shell:
/// it knows unquoted whitespace as the word separator, `;`, `|`, `&`, `(`,
/// `)` and a newline as command separators, `>` and `<` as redirection (the
/// next word is a target, not a command), `\` as an escape, `'` and `"` as
/// quoting, and a `#` at a word start as a comment to the end of the line.
/// Words inside quotes are words like any other; a quoted string may hold
/// prose, and prose is not a path unless the package carries it.
fn script_words(script: &str) -> Vec<ScriptWord> {
    let mut reader = ScriptReader {
        script,
        words: Vec::new(),
        word: String::new(),
        opened: None,
        next: WordPosition::Command,
    };
    reader.read();
    reader.words
}

struct ScriptReader<'script> {
    script: &'script str,
    words:  Vec<ScriptWord>,
    /// The word being read, quotes stripped.
    word:   String,
    /// Byte offset of the word being read; `None` while no word is open.
    opened: Option<usize>,
    /// The position the next word is read in.
    next:   WordPosition,
}

impl ScriptReader<'_> {
    fn read(&mut self) {
        let mut previous = '\0';
        let mut quote = None;
        let mut characters = self.script.char_indices().peekable();
        while let Some((offset, character)) = characters.next() {
            if let Some(open) = quote {
                if character == open {
                    quote = None;
                } else if open == '"' && character == '\\' {
                    self.push(offset, character);
                    if let Some((next_offset, next)) = characters.next() {
                        self.push(next_offset, next);
                    }
                } else if character.is_whitespace() {
                    self.end_word();
                } else {
                    self.push(offset, character);
                }
                previous = character;
                continue;
            }

            match character {
                '\\' => {
                    self.push(offset, character);
                    if let Some((next_offset, next)) = characters.next() {
                        self.push(next_offset, next);
                    }
                }
                '\'' | '"' => quote = Some(character),
                character if character.is_whitespace() => {
                    self.end_word();
                    if character == '\n' {
                        self.next = WordPosition::Command;
                    }
                }
                ';' | '|' | '(' | ')' => {
                    self.end_word();
                    self.next = WordPosition::Command;
                }
                '&' if !matches!(previous, '>' | '<' | '|') => {
                    self.end_word();
                    self.next = WordPosition::Command;
                }
                '>' | '<' => {
                    self.end_word();
                    self.next = WordPosition::Argument;
                }
                '#' if self.opened.is_none() => {
                    for (_, commented) in characters.by_ref() {
                        if commented == '\n' {
                            self.end_word();
                            self.next = WordPosition::Command;
                            break;
                        }
                    }
                }
                character => self.push(offset, character),
            }
            previous = character;
        }
        self.end_word();
    }

    fn push(&mut self, offset: usize, character: char) {
        self.opened.get_or_insert(offset);
        self.word.push(character);
    }

    /// Close the open word, if any. A command-position word that is a real
    /// command consumes the command position; a reserved word or an
    /// assignment leaves it for the word that follows.
    fn end_word(&mut self) {
        let Some(offset) = self.opened.take() else {
            return;
        };
        let text = std::mem::take(&mut self.word);
        let position = self.next;
        if position == WordPosition::Command
            && !SCRIPT_COMMAND_PREFIXES.contains(&text.as_str())
            && !is_assignment(&text)
        {
            self.next = WordPosition::Argument;
        }
        self.words.push(ScriptWord {
            text,
            position,
            offset,
        });
    }
}

/// Extract the file references a command node's `script` attribute names.
///
/// The walk is [`script_words`] over the script. A word that is shaped like a
/// package file (it contains `/`, is relative, and carries none of the shell
/// characters in [`SCRIPT_TOKEN_DENYLIST`]) is a reference in command
/// position, always — the command must exist when the run starts — and in
/// argument position only as a conditional one: the consumer decides by
/// whether the package carries the file, because a script creates, tests and
/// names paths at run time (`mkdir -p assets/shared`, `test -f out/report`)
/// that are not files it ships. The slash requirement keeps commands (`sh`,
/// `just`, `true`) and arguments (`develop`, `--work-item`) out of the
/// vocabulary; Fabro's script file references are always paths under the
/// package. Words with template syntax are skipped, not refused: Petri
/// renders script text through the workflow template, so a script may carry
/// dynamic content the static-reference rule rightly rejects.
fn collect_script_references<'graph>(
    node: &'graph NodeDecl,
    script: &'graph str,
    line: u32,
    column: u32,
    found: &mut Vec<GraphReference<'graph>>,
) {
    for word in script_words(script) {
        if !is_file_word(&word.text) {
            continue;
        }
        // `script_words` hands back text that slices out of the script:
        // quotes are dropped and escapes are kept, so a word is not always a
        // substring; borrow the script when it is, and keep the owned text
        // otherwise.
        let reference: &'graph str = match script.get(word.offset..word.offset + word.text.len()) {
            Some(slice) if slice == word.text => slice,
            _ => continue,
        };
        let kind = match word.position {
            WordPosition::Command => GraphReferenceKind::Script { reference },
            WordPosition::Argument => GraphReferenceKind::ScriptArgument { reference },
        };
        found.push(GraphReference {
            kind,
            node: Some(&node.id),
            line: line
                + u32::try_from(script[..word.offset].matches('\n').count()).unwrap_or(u32::MAX),
            column,
        });
    }
}

/// Whether a script word is shaped like a package-root file path.
fn is_file_word(word: &str) -> bool {
    word.contains('/')
        && !word.starts_with(['/', '-', '~'])
        && !word
            .chars()
            .any(|character| SCRIPT_TOKEN_DENYLIST.contains(&character))
        && validate_static_reference(word, ReferenceKind::ScriptFile).is_ok()
}

#[cfg(test)]
mod tests;
