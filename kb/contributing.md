# Contributing to PeakBot and the KB

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `agents.md` (root contributor guide), `.gitea/workflows/ci.yml`, `release-notes/README.md`, `Makefile`

---

## Summary

Work on PeakBot goes through a worktree, a pull request, the pre-commit gate, and a CI run; no task commits directly to `master`. This file is the short operational companion to the root `agents.md`, which remains the contributor front door and the full procedure. It records the worktree/PR rules, the exact pre-commit commands, the Zen and comment expectations, the release-notes requirement, and the KB maintenance/validation runbook. Deep build, test, release, and operations detail lives in the owning domain files.

---

## Worktree and PR workflow

The full procedure is in root `agents.md` §Worktree Workflow; do not copy it here. The invariants:

1. Every task gets its own worktree and branch: `git worktree add ../peakbot-<slug> -b <type>/<slug>` from up-to-date `origin/master`.
2. Implement, validate, and push; open a PR. Every PR adds an entry to `release-notes/current.md`.
3. Watch CI to green (`.gitea/workflows/ci.yml`); fix and re-push on failure.
4. Merge only when explicitly instructed; otherwise leave the PR for a human. Clean up the worktree and branch only after the branch is actually merged.

Never commit product code directly to `master`. Keep the diff scoped: the KB change is `kb/**`, the narrow `.gitignore` negation, and the release-notes bullet.

---

## Pre-commit gate

Run from the repository root before any commit — the same trio CI enforces:

```bash
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

If clippy fires, fix it. The only escape hatches are a scoped `#[allow(clippy::lint_name)]` with a one-line justification, or `#[allow(dead_code)]` on test utilities with a comment naming the future use. Never blanket-allow at crate level. The fuller CI matrix (workspace crates, Local edition, frontend, static suites) is in `testing.md`.

---

## Zen review and comments

- No implementation begins without a Zen review of the problem statement, planned approach, and tradeoffs. Simplicity first; remove what can be removed; do not expand scope.
- Comments are signal, not narration: 2–3 lines maximum, explain *why* (the gotcha, invariant, or non-obvious reason), not *what*. No plans, staging, or temporal narration. Fix stale comments when touching a file.
- Prefer pointers to authoritative docs over copying a second explanation into code or the KB.

---

## Project memory

- `memory.md` at the main checkout root is a living lead file, not an authority and not this KB. A fresh worktree may not contain it; read the main checkout's copy when yours lacks one.
- Record durable lessons there after a task, but verify every claim against code/tests before promoting it here. Keep one-off host details, secrets, and unverified operational lore out of the KB.
- A fresh worktree may need `cd web && npm ci && npm run build` before broad Rust UI tests; if a UI suite fails on a stub, that is the first thing to check (operational lead, not a product contract).

---

## Release notes

Every PR adds a user-facing bullet to `release-notes/current.md` under the existing heading that fits (Performance, Cloud Mode, Developer Experience, Fixes). `make release-bump` promotes `current.md` to `release-notes/<v>.md`; never edit a tagged notes file. The release contract is in `release.md`.

For the KB itself, the release-notes entry is one bullet under Developer Experience naming `kb/agents.md` and stating that no product behaviour changed.

---

## Maintaining the KB

The template is `kb/_templates/new-file.md` — copied verbatim, never edited. Full rules live in `kb/agents.md` §Maintaining This KB; this section is the operational sequence.

**Add a file:** copy the template to the correct location; fill metadata; write `## Summary`…`## Changelog` (add `## Open Questions` only if needed); add the Directory Map entry (prefix `⚠️` if it has an open question) and a status row if the area is new, then run the checks below.

**Update a file:** edit the owning section (one fact, one home — cross-link, don't copy); add sources; bump `last_updated`; append a Changelog line naming the verification commit; mark a resolved OI ✅ in both the domain file and `project/open-issues.md`, removing the map's ⚠️ only if no other OI remains.

**Conventions:** absolute `YYYY-MM-DD` dates; repo-relative backticked paths; relative `kb/` links or absolute `https://`; code/tests at the pin win (stale docs recorded in `reference.md`); no secrets, generated artifacts, internal reports, or speculative roadmap; ≤250 lines; `verified`/`inferred`/`speculative` labels.

---

## Validating the KB

Run from the repository root. A clean run produces no output from checks 1–6 and no unexpected paths from check 9.

```bash
#-- 1. Exactly 28 Markdown files
find kb -name '*.md' | wc -l

#-- 2. Metadata + sections in every content file
find kb -name '*.md' ! -path 'kb/_templates/*' ! -name 'agents.md' | while read -r f; do
  for s in 'last_updated:' 'confidence:' 'source_of_truth:' '## Summary' '## Reference Docs' '## Changelog'; do
    grep -qF "$s" "$f" || echo "MISSING $f: $s"
  done
done

#-- 3. Index sections, in order
for s in '## How to Use This KB' '## Agent Behaviour Rules' '## Maintaining This KB' '## Directory Map' '## Quick Status Summary' '## Key External Links' '## People'; do
  grep -qF "$s" kb/agents.md || echo "MISSING: $s"
done

#-- 4. Directory map vs disk (basenames)
map=$(sed -n '/^## Directory Map/,/^## /p' kb/agents.md | grep -oE '[A-Za-z0-9_.-]+\.md' | sort -u)
disk=$(find kb -name '*.md' -printf '%f\n' | sort -u)
comm -3 <(printf '%s\n' "$map") <(printf '%s\n' "$disk")

#-- 5. OI propagation (every OI referenced; no undefined OI)
defined=$(grep '^### OI-' kb/project/open-issues.md | sed -E 's/^### (OI-[0-9]{2}).*/\1/' | sort -u)
used=$(grep -rhoE 'OI-[0-9]{2}' kb --include='*.md' --exclude='open-issues.md' | sort -u)
comm -3 <(printf '%s\n' "$defined") <(printf '%s\n' "$used")

#-- 6. Relative links resolve
python3 - <<'PY'
import os, re, sys
bad = []
for root, _, files in os.walk("kb"):
    if "_templates" in root.split(os.sep):
        continue
    for fn in files:
        if not fn.endswith(".md"):
            continue
        p = os.path.join(root, fn)
        for m in re.finditer(r"\]\(([^)]+)\)", open(p, encoding="utf-8").read()):
            t = m.group(1).split("#")[0].strip()
            if not t or t.startswith(("http://", "https://", "mailto:", "#")):
                continue
            q = os.path.normpath(os.path.join(root, t))
            if not os.path.exists(q):
                bad.append(f"{p}: {t}")
print("\n".join(bad))
sys.exit(1 if bad else 0)
PY

#-- 7. Line budget
find kb -name '*.md' -exec wc -l {} + | awk '$1>250 && $2!="total" {print}'

#-- 8. Credential shapes (review any hit; placeholders only)
grep -rInE 'sk-|ghp_|xox[baprs]-|discord(app)?\.com/api/webhooks|BEGIN .*PRIVATE KEY|AKIA' kb && echo "review above" || true

#-- 9. Git visibility and scope
grep -n '^!/kb/\*\*/\*\.md$' .gitignore
git check-ignore -q kb/agents.md && echo "IGNORED" || echo "visible"
git status --short
```

Also check by eye: every cited `source_of_truth`/Reference Docs path exists (`test -e <path>`), no absolute local or temporary-report paths appear, the template was byte-identical at creation (do not edit it), and `release-notes/current.md` contains `kb/agents.md`. `git status --short` must show only `kb/`, `.gitignore`, and `release-notes/current.md`.

---

## Reviewer checklist

- [ ] The file is in the Directory Map and has a status row; `⚠️` iff it has an open question.
- [ ] Metadata, `## Summary`, `## Reference Docs`, and `## Changelog` are present; the file is ≤250 lines.
- [ ] Every relative link and cited source path resolves.
- [ ] Every OI in the file is defined in `project/open-issues.md`, and every defined OI is referenced somewhere.
- [ ] No secrets, absolute local paths, generated artifacts, or copied long docs.
- [ ] `release-notes/current.md` has the PR bullet.

---

## Known Behaviour / Constraints

- The KB is in the main repository, not a separate repo; `desktop/` and `mobile/` are workspaces, not separate repos, so no pointer files are needed.
- A KB change is documentation-only; it must not alter product code, workflows, Makefile, Dockerfiles, or the root `agents.md`.
- `.gitignore` has a global `*.md` rule; the KB is visible only through the narrow `!/kb/**/*.md` negation. Do not broaden it to `!kb/**`.
- `git status` may show all KB files as untracked before the PR is staged; that is expected, not a failure.

---

## Reference Docs

- `agents.md` — contributor front door: worktree, PR, pre-commit, comment style, release notes, KB rules
- `.gitea/workflows/ci.yml` — the CI gate this file mirrors
- `release-notes/README.md` — notes convention and required-file rule
- `Makefile` — `release-bump`, `release-tag`, and the build/test targets referenced above
- `kb/_templates/new-file.md` — the only file template; copied verbatim, never edited
- `kb/project/open-issues.md` — the canonical OI registry used by the validation runbook
- `kb/agents.md` — the KB index and its maintenance/validation pointer

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — worktree/PR invariants, pre-commit gate, Zen/comment rules, release-notes requirement, KB maintenance and the runnable validation checklist.
