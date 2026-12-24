# hyprv: roadmap index

Read [`.claude/CLAUDE.md`](CLAUDE.md) first. This file only points into `.claude/plans/`; keep it short.

## North star

Replace VMPlex with a Hyper-V client that:

- hosts the Remote Desktop control out of process, so that closing a tab frees everything it leaked;
- shows VM sessions side by side in tabs that can move to windows of their own;
- does what VMPlex and Hyper-V Manager do: snapshots, settings, basic and enhanced sessions, remote hosts, creating VMs;
- ships as a signed MSIX package that updates itself.

## Plans

| File | What's in it | When to read |
|------|--------------|--------------|
| [`plans/roadmap.md`](plans/roadmap.md) | What isn't done | Before picking up new work |
| [`plans/open-questions.md`](plans/open-questions.md) | Decisions to make before starting an area | When that area comes up |
| [`plans/decisions.md`](plans/decisions.md) | Settled calls: **don't second-guess these** | Before reworking an area |
| [`plans/completed/changelog.md`](plans/completed/changelog.md) | What shipped | You usually don't need it |

## In flight

Claim an area here before working in parallel, and clear it afterwards. The areas are in the `multi-agent` skill.

```
(none)
```

## Maintaining this

- **Work lands**: remove it from the roadmap and add a line to the changelog.
- **New settled call**: `plans/decisions.md`.
- **New gotcha**: `docs/GOTCHAS.md`, never here.
