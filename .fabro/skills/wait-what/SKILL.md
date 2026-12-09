---
name: wait-what
description: Use this skill whenever you are about to ask the human operator a question through a HITL question tool (request_user_input / AskUserQuestion). It mandates the context pitch: the Markdown the operator must read to answer responsibly — why the questions exist, what was tried, what the options trade off. Written in operator-facing German, ASD-STE100 style, the repo's ubiquitous language.
---

# Wait-What — the HITL context pitch

A question tool call without its context is a question the operator cannot
answer responsibly. The WHY of a question lives in the asking agent's head;
the pitch moves it onto the run page, above the question and option
controls, where the operator reads it before choosing.

## The rule

Before you call the question tool (`request_user_input`,
`AskUserQuestion` — every naming variant), write the context pitch and put
it in each question's `context` field:

1. **Write the pitch first, then the questions.** Drafting the pitch often
   dissolves the question — if the answer becomes obvious while writing,
   do not ask; act, and report. The pitch is the grilling's opening turn.
2. **One pitch per question batch, carried per question.** Every question
   in the call carries the `context` field; the pitch names the decision at
   hand, not a transcript of the whole run.
3. **The pitch answers, in this order:**
   - Why these questions exist at all (what blocks proceeding).
   - What was already tried or ruled out, with the evidence.
   - What each option trades off (the decision's consequences, not
     restatements of the labels).
   - What happens if the operator declines or defers.

## Language and style

- **Operator-facing German** (ADR-0033's second exemption, directive
  2026-12-07 / denkhaus/work#2034: the HITL `context` field is German by
  directive). This field is the exemption — every OTHER written artifact
  stays English.
- **ASD-STE100 style**: short sentences, one idea per sentence, only words
  the dictionary lists; no idioms, no passive chains.
- **The repo's ubiquitous language**: domain terms (glossary terms,
  component names, tracker vocabulary) verbatim — never translated, never
  paraphrased. Domain vocabulary stays German-embedded English.
- **Markdown**: headings, lists, code spans for identifiers — the run page
  renders the field as Markdown above the controls.

## Shape

```markdown
## <the decision in one line>

<Why this is open: one or two sentences.>

- Tried: <what was tried, with the result>
- Ruled out: <what cannot work, with the reason>

<What each option trades off, one line per option.>
```

## Boundaries

- The `context` field is OPTIONAL on the wire — a context-less question
  still works everywhere; the mandate lives in the prompts and this skill,
  not in the server.
- Never put secrets, tokens, or full file dumps in the pitch: name the
  file and the line range instead.
- The pitch is not a report: no stage narration, no process diary — only
  what the operator needs to decide.
