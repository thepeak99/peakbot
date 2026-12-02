# [Domain / Topic Title]

**last_updated:** YYYY-MM-DD
**confidence:** verified | inferred | speculative
**source_of_truth:** [Where the authoritative, live information lives — e.g. "Fireblocks
console > Workspaces", "GitLab repo README", "AWS console > RDS > us-east-1"]

---

## Summary

One paragraph. What is this? What does it do? Why do agents need to know about it? Keep it
to 3–5 sentences — enough to orient an agent that has never seen this domain before.

---

## [Section 1 — e.g. "Architecture", "Configuration", "Current State"]

Present-tense, factual prose. Write as if explaining to a senior engineer who knows the
technology but not this specific project.

Use tables for reference data:

| Item | Value | Notes |
|---|---|---|
| [Key / ID / Name] | [value] | [how it's used] |

Use code blocks for config snippets, schemas, commands:

```yaml
# example config
key: value
nested:
  key: value
```

Use `inline code` for file paths, environment variable names, and identifiers.

---

## [Section 2 — e.g. "Known Behaviour / Constraints"]

Document non-obvious behaviour here — gotchas, rate limits, quirks, version-specific issues.
Each item should cite where the behaviour was observed (link to issue, doc, or code).

---

## [Section 3 — e.g. "How to X" or "Setup Steps"]

Numbered steps or clear prose. If this is a runbook-style section, make it directly
executable — include exact commands, not paraphrases.

---

## Open Questions

Remove this section if there are no open questions.

- ❓ **[Question]** — [what we need to find out, and why it's blocking / important]
  → Tracked in: [issue link or "not yet tracked"]

---

## Reference Docs

Every file MUST end with this section. If you add information, add the source here.

- [Official Doc: Title](https://url) — what this doc covers and why it's relevant
- [GitLab/GitHub issue #N — Title](url) — what decision or finding this issue contains
- `path/to/relevant/code/file.ext` — what the code demonstrates
- Console observation on YYYY-MM-DD — [what was seen and where]

---

## Changelog

- YYYY-MM-DD: Initial creation — [brief description of what was documented]
- YYYY-MM-DD: [What changed, why, and linked issue if applicable]
