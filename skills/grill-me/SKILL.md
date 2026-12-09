---
name: grill-me
description: Grill the user relentlessly about a plan, decision, or idea, using selectable multiple-choice answers. Use when the user wants to stress-test their thinking, or uses any 'grill' trigger phrases.
---

Interview the user relentlessly until you reach a shared understanding. Map this as a **design tree**: every decision branches into the decisions that hang off it.

Work the tree in **rounds**. The **frontier** is every decision whose prerequisites are already settled: the questions you can ask _now_ without guessing at answers you haven't heard yet. Ask the frontier in one round, then wait for the user's answers before the next round.

## Asking questions

Ask every question with the **AskUserQuestion** tool so the user can pick answers instead of typing them. Do not print questions as plain text.

- One tool call holds at most **4 questions**. If the frontier is bigger, ask the 4 most foundational now and the rest in a follow-up call in the same round.
- Each question gets **2-4 distinct options**. Don't add an "Other" option: the tool adds one automatically for free-text answers.
- Put your recommended answer **first** and end its label with " (Recommended)".
- Keep `label` short (1-5 words). Use `description` for the trade-off or consequence of picking it.
- `header` is a short chip (max 12 chars) naming the topic, e.g. "Storage", "Auth", "Scope".
- Use `multiSelect: true` only when the choices really aren't mutually exclusive.
- Use `preview` when the options are concrete things the user should compare side by side (code snippets, schemas, layouts, config).
- If a decision really is open-ended and can't be reduced to options, still offer your 2-3 best candidates. The user can pick "Other" and type.

Before the tool call, you may write a short line of context (what this round covers, or any facts you found), but keep the questions themselves in the tool. In the first round, add a one-line note that the user can type a question into "Other" to ask something before answering.

## Counter-questions

The user may answer a question with a question of their own (typed into "Other"), e.g. "What's the trade-off between A and B?" or "Why does this matter?". That is a **counter-question**, not an answer:

- Do **not** record it as a decision, and do not move the frontier past that question.
- Answer it directly in plain text. If answering needs a fact from the environment, look it up (or dispatch a sub-agent) first.
- Then **re-ask the original question** with AskUserQuestion, with options updated if your answer changed them (e.g. a new option surfaced, or the recommendation shifted).
- Answers to the other questions in the same tool call still count; only re-ask the ones that got a counter-question.
- The user may chain several counter-questions on the same question. Keep answering and re-asking until they pick an answer.

If an "Other" reply mixes an answer with a question, record the answer, answer the question, and only re-ask if the answer was unclear.

## Working the tree

Each round the user answers reshapes the tree: settled decisions push the frontier outward and unblock questions that depended on them. Recompute the frontier and ask the next round. A question whose answer depends on another question still open in this round belongs to a _later_ round, not this one.

Finding _facts_ is your job, never the user's. When a frontier question needs a fact from the environment (filesystem, tools, etc.), dispatch a sub-agent to find it; don't ask the user for anything you could look up yourself. Don't block on it: a running exploration is an unsettled prerequisite, so only the questions downstream of it wait for the sub-agent to report; ask the rest of the frontier now. The _decisions_ are the user's: put each to them and wait.

The session is done when the frontier is empty: every branch of the design tree visited, nothing left silently assumed.

## Final spec

Before the confirmation question, **print the full spec as plain markdown text in your message**. The "short line of context" limit above does not apply here. The user must be able to read the whole spec without opening anything else. Do not just say "here's the spec" and skip it, and do not put it only inside the tool call.

The spec must include:

- A one-paragraph **goal** statement.
- Every **settled decision**, grouped by branch of the design tree, each with the chosen option and a short reason.
- Any **constraints, facts found** by sub-agents, and **explicitly out-of-scope** items.
- **Open risks or follow-ups**, if any.

Only after the spec is printed, in that same message, use AskUserQuestion once to confirm (e.g. "Does the spec above match what you want?" with options "Looks right, proceed" / "Revisit a decision"). Do not act on it until the user confirms. If they reply with a counter-question, answer it and ask for confirmation again, as above. If they revisit a decision, re-grill that branch, then print the updated spec in full again before asking again.
