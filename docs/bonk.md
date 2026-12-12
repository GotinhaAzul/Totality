# Bonk: turn corrections into enforced rules

When the agent does something you have told it not to do, bonk it. Each bonk is
a complaint you write in the moment. Later, the bonks are distilled into lint
rules, and the harness checks every tool call against those rules before it
runs. The correction is enforced by code from then on; it does not depend on
the model remembering a prompt.

```text
/bonk Don't write 'x = str(input(""))'; input() already returns a string
  … later …
/bonk distill      # a fresh-context model drafts rules; you review them
/bonk apply        # written to the rule file; enforced from the next call
```

The next time the agent writes a 200-line `.py` file containing
`name = str(input("name? "))`, the file is written and the model sees this at
the top of the result:

```text
[bonk rule "py-input-str": input() already returns str; drop the str() around
it. (matched at line 42: `name = str(input("name? "))`)]
This change was applied, but the flagged text must be fixed before you finish:
make a small edit to app/main.py now; keep the rest of the file.
```

If the model tries to finish with that line still in the file, the harness sends
it back with the file and line. The other 199 lines are kept.

## 1. Bonk

`/bonk <complaint>` in the TUI, or `tot bonk add <complaint>` from another
terminal. Bonking does not interrupt the turn; you can bonk while the agent is
still working.

The harness records the evidence along with the complaint: your last prompt and
the agent's last six tool calls on the active branch (arguments clipped,
already redacted like the session). `tot bonk add` takes them from this
project's latest session; `--no-context` leaves them out.

Bonks go to one global log, `<data dir>/bonks.jsonl` (for example
`~/.local/share/totality/bonks.jsonl`), one JSON object per line.

| Command | What it does |
|---|---|
| `/bonk` or `/bonk list` | Pending bonks and the number of rules in force |
| `/bonk all` | Every bonk, including distilled and dismissed ones |
| `/bonk rules` | The rules in force, and any errors in the rule files |
| `tot bonk list [--all] [--json]` | The same, from the shell; `--json` also prints the file paths |

## 2. Distill

`/bonk distill` (or `tot bonk distill`) sends up to 20 pending bonks, with their
evidence and the rules already in force, to the model. The model gets a fresh
context with no tools, so the session that made the mistake has no influence
on the result. It answers with JSON: rules, plus the bonks it skipped and why
(for example "tone is not a pattern; put it in AGENTS.md").

The harness checks every drafted rule before proposing it:

- the regex compiles and does not match empty text (a rule that would fire on
  every call is dropped);
- it cites a bonk from this distill;
- its id is new (an id that is already taken gets a `-2` suffix);
- it is **replayed** against the calls captured with its bonk, and the proposal
  says whether it would have caught them. "matches none of the captured calls"
  means the pattern is probably wrong.

The proposal is shown in full: a diff of the rule file and the evidence for each
rule. In the TUI, `/bonk apply` writes it and `/bonk discard` drops it; Esc
cancels a distill that is still running. `tot bonk distill` is a dry run, and
`--apply` writes. Applying marks each bonk `distilled` (with its rule ids) or
`dismissed` (with the model's reason). A bonk that got neither stays pending.
If the rule file changed after the proposal was made, applying is refused.

### Use another agent instead

Nothing here requires Totality's model. Any agent or script can do the distill
step:

1. `tot bonk list --json` gives the pending bonks, their evidence, and the
   paths of the log and the rule files.
2. Write rules to the rule file in the format below.
3. `tot bonk check` validates the files (exit 1 on any error).
   `tot bonk check some/file.py` lints a file as if it were being written, which
   is a quick way to test a pattern.
4. `tot bonk resolve <id>… --rule <rule-id>` marks bonks done, or
   `--dismiss --note "<why>"` dismisses them.

## 3. Enforce

Before a call runs, after the permission policy and `pre_tool` hooks, the
harness matches the text the call would add against every rule:

| Tool | Text that is checked |
|---|---|
| `write` | `content` |
| `edit` | `new` |
| `patch` | `replacement`, or the `text` of each operation |
| `bash`, `bg` | `command` |
| any other tool (MCP, external) | every string in its arguments |

A match whose text is already in the file (or in an edit's `old`) is ignored, so
a rule fires when the mistake is made, not on existing code the agent happens to
touch.

- `action = "fix"` (the default):
  - **File changes** (`write`, `edit`, `patch`) land. The rule's message goes in
    front of the result, and the turn **does not finish while the flagged text
    is still in the file**: the model is sent back with each `file:line` to fix,
    up to two times per turn, the same budget the verify gate uses. If the text is
    still there after that, the turn ends as **Blocked** and a `bonk_unfixed`
    guard trip is recorded in the session. Use `warn` for advisory rules. A mistake on one line never
    throws away the rest of a large write.
  - **Commands and other tools** are denied with code `bonk_rule`, because there
    is nothing to fix once a command has run, and a rerun loses nothing.
- `action = "block"` denies any call outright, file changes included. Use it
  only for text that must never reach disk, such as a credential pattern.
- `action = "warn"` lets the call run and puts the message in front of its
  result. Nothing is enforced.

Every hit is recorded in the session as a `bonk-hit` entry (rule, action, tool,
call id, file, line, matched text, and whether a fix is pending), and the transcript shows a `[bonk]` notice. Rule files
are re-read when they change, so a rule you apply mid-session is enforced on the
next call.

## Rule files

Two files load, and both are optional:

- `<config dir>/bonk-rules.toml` (for example `~/.config/totality/bonk-rules.toml`):
  your own rules, always loaded. Distill writes here.
- `.harness/bonk-rules.toml`: rules for the project, shared by committing the
  file. These load only in a trusted project, like the rest of `.harness/`,
  because their messages are put in front of the model.

```toml
[[rule]]
id = "py-input-str"                 # letters, digits, - _ .
message = "input() already returns str; drop the str() around it."
pattern = 'str\(\s*input\s*\('      # Rust regex, multi-line mode
paths = ["*.py"]                    # optional; globs on the target file
tools = ["write", "edit", "patch"]  # optional; this is the default; "*" = all
action = "fix"                      # fix (default), block, or warn
bonks = ["b261129-212452-0637"]     # optional; where the rule came from

[[rule]]
id = "use-uv"
message = "Run Python through uv: `uv run script.py`, not python3."
pattern = '(^|[;&|]\s*)python3?\s'
tools = ["bash", "bg"]
action = "warn"
```

Patterns use the Rust [`regex`](https://docs.rs/regex) syntax, which has no
lookaround and no backreferences. `^` and `$` match at the start and end of each
line. A glob without `/` also matches in subdirectories (`*.py` matches
`src/app/main.py`). A path-scoped rule never fires on a call that has no file,
such as `bash`. A rule that does not compile is skipped, and the error appears
in `/bonk rules` and `tot bonk check`. The other rules still load.

Rules can only stop or annotate a call. They cannot allow anything the
permission policy would not.
