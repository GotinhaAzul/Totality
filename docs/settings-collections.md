# Config collections in Settings

Open **Settings → Files → Manage collections** (or `/settings collections`).
Select a group, choose a saved entry or **Add entry**, and edit the fields.
For an agent or model preset, **Override a built-in** creates a sparse global
entry containing only the fields you change. It never copies effective values
from another origin.
**Enter** in a field sets the draft, not the file. **Esc** cancels the field;
**Esc** again from the entry discards the draft. Choose **Review changes**
and then **Confirm save**. Removal is also reviewed separately.

This edits only the **global source**. It does not flatten the effective
configuration, change the active session, execute hooks or verification,
connect to MCP, or apply permissions to this running session. Saved values are read at the next
configuration load. Built-ins, environment, trusted project configuration,
profile directories and accepted/detected verification are separate layers.

| Group | Writable scope |
| --- | --- |
| Agent profiles | Add/edit/remove; description, packs, tools and model profile. No arbitrary file selection for prompt text. |
| Model profiles | Add/edit/remove; match, tool behavior, sampler values, stop, context, vision and thinking policy. Arbitrary request-body tables (`extra_body`, `thinking_control`) remain unchanged unless the whole entry is explicitly removed. |
| MCP | Edit an existing global server's timeouts; disable it or its instructions. No enable, new transport, retargeting or credential/env/header changes; another trusted config can contribute credentials for the same server. |
| Lifecycle hooks | Add/edit/remove; event, argument vector, timeout, failure policy. No shell parsing. Input can be pasted one literal argument per line. |
| Permission rules | Add/edit/remove global rules; maintain order and append new rules. Ask/Deny only. Existing Allow entries can be removed or explicitly converted to Ask/Deny. Restoring other defaults (including removing Deny) can change access on the next load. |
| Verification steps | Add/edit/remove ordered global steps, with name, argument vector, timeout. No detected/project steps are imported. |

Existing command arguments and command patterns never prefill a field, appear
in a terminal frame, or get put into the chat composer or history. Blank does
not clear a secret field; **Clear override** stages its removal. An explicitly
empty item list sets `[]`, which differs from removing an inherited list override. A rule/step that
fails the actual config schema, policy compiler, or required executable checks
cannot be saved. Numeric model settings use the scalar settings parser.

This editor preserves unrelated TOML, including comments, and writes private
files using an atomic replacement. Totality writers use a nonblocking lock;
an already changed global source is rejected without writing. External editors
do not participate in the lock: avoid simultaneous writes. Symbolic links,
nonregular files, and configs above 1 MiB are refused. This is not a generic
TOML, secret, project-trust, workflow, skill, theme, or custom-tool editor.

Review lists the actual nonsecret values that change, including swaps in a
tool list. Oversized changes are refused rather than silently truncated.
