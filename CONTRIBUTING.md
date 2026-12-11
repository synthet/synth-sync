# Contributing

## Tracker snapshot (`.agent-flow/tickets.jsonl`)

Work is tracked with [agent-flow](https://github.com/synthet/synthet-agent-flow). Each PC keeps
its own tracker database, and `.agent-flow/tickets.jsonl` is the committed snapshot that carries
ticket state between them.

- **Feature PRs leave `tickets.jsonl` out.** Every PR that carried it conflicted with the next
  one on GitHub, which ignores the `merge=union` rule in `.gitattributes`. Stage your code paths
  explicitly rather than with `git add -A`.
- **A separate tracker PR exports it.** After feature PRs merge, open a PR that changes only
  `.agent-flow/tickets.jsonl` (`agent-flow export` writes it).
- **After merging `main` locally,** the union rule keeps both sides' lines, so a ticket can
  appear twice. Rebuild the snapshot from the tracker:

  ```bash
  agent-flow import .agent-flow/tickets.jsonl && agent-flow export
  ```

- **Check the snapshot** before committing it:

  ```bash
  python scripts/check-tickets-jsonl.py
  ```

  It exits 1 and names the ticket ids that appear on more than one line, or lines that aren't
  JSON.
