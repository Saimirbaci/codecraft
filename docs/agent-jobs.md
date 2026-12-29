# Agent jobs: modes, checkpoints and diffs

The Agents tool window runs coding agents (Claude Code, Codex, Grok, Antigravity, Prime Agent,
DeepSeek Harness) as jobs. Each job has a **mode** that decides how much it may do without asking.
The engine code is in `crates/engine/src/agents.rs` and `agent_checkpoints.rs`; the snapshots
themselves are in `crates/agent/src/checkpoint.rs`.

## Modes

| Mode | What the agent may do | How you control it |
|---|---|---|
| **Auto** | Edits the project and runs commands without asking (the CLI's permission bypass). | Every turn is checkpointed: see what it changed and rewind. Optional OS sandbox. |
| **Ask** | Every file edit and command becomes an approval card (ACP). | **Accept edits** skips the card for edits inside the project (still undoable in the editor); commands still ask. |
| **Review** | Works in its own git worktree. | Every changed file is accepted or rejected one by one; nothing reaches the project before that. |

Whatever the mode, these requests from an Ask job are **asked every time**, never with "Always":
`git push` (with any options, also inside `sh -c …` or `&&` chains), `gh pr create|merge` and
`glab mr create|merge`. Their card is titled "Publish: …". Edits outside the project are
never accepted automatically.

Commands: `agent.start {…, acceptEdits}`, `agent.setAcceptEdits {job, on}` (the same switch on a
running Ask job; the job header has it too).

## Checkpoints

For **Auto and Ask** jobs in a git repository, CodeCraft snapshots the project's files **before
and after every turn**:

- A turn waits for its "before" snapshot (typically tens of milliseconds; the job shows
  *Preparing*), so the agent can't change a file before it is recorded.
- Snapshots are commits that only hidden refs point at:
  `refs/codecraft/checkpoints/<session>/t<turn>-before|after`. They are made with a temporary
  copy of the index, so **your branch, index, stash and files are never touched**. `git branch`
  and `git log` don't show them; `git log --all` and `git for-each-ref` do.
- Ignored files aren't in a snapshot. Neither is `.codecraft/`, nor are untracked files larger
  than 50 MB (they are listed in the snapshot's message and a rewind never deletes them).
- Only the project directory is covered, even when it is a subdirectory of a bigger repository.
- The last 50 turns of a job are kept. Deleting the session (History › Delete, Clean Up) deletes
  its refs; git removes the unreferenced objects later (`git gc`).

The job view lists the turns (**Turns · N**): each turn's prompt, how many files it changed, and
the diff of each file. **↺ Rewind** on a turn puts the files back to how they were before that
turn:

- The current files are snapshotted first; **↶ Undo Rewind** restores them.
- Files the turn added are deleted (and folders left empty); changed and deleted files are
  restored. Only the working tree changes, not the index.
- It is refused while the agent works, while it waits for an approval, or while an editor of the
  project has unsaved changes. Open editors reload afterwards.
- The agent's conversation can't be rewound, so your next message to it starts with a note that
  says which turn the files went back to.

Not a git repository? Jobs run without checkpoints, and the feed says so once. Turn them off in
`agent.settings {checkpoints: false}`.

Commands: `agent.checkpoints {job}`, `agent.checkpoint.diff {job, turn, path}` (loads in the
background: `{loading: true}` until then), `agent.checkpoint.rewind {job, turn}`,
`agent.checkpoint.undoRewind {job}`.

## Diffs

Every diff (reviews, turns, approval cards, VCS) has the same toolbar: previous/next change
(F7/⇧F7), side by side, ignore whitespace, all lines, and **Find in diff** (⌘F while the pointer
is over the diff; Enter / ⇧Enter step through the matches, Escape clears).

Settings › Editor › Color Scheme › **Colour-blind friendly diffs** shows added and removed lines in
blue and orange instead of green and red (`diff_colorblind`).
