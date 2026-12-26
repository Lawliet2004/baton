## Project state (Baton)

- Call `baton_status` at the start of every session, before anything else.
- Call `baton_verify` before saying that tests, build or lint pass. Report what it returned.
- Call `baton_recall` before undoing an earlier design choice.
- Record decisions with their reasons using `baton_record`. Resolve blockers and next steps when they are done.
- Record a `handoff`, and a `next_step` if work remains, before stopping.
- If checks are not trusted, ask the user to run `baton trust`. Do not run it yourself.
