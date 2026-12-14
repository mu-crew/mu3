# Models

Pick provider, model and effort per role when you delegate.

**Discover, don't guess.** Call `orchestrator_capabilities` once per thread (with `search` for
others) and check each provider's `constraints` and `runtimeModes`. Pass the choice as
`delegate_task` `target: {providerInstanceId, model, options}` where `options` is an object
(never a list), e.g. `{"effort": "medium"}` for Claude or `{"reasoningEffort": "high"}` for
Codex/Muse. Mirror it into the run via
`mu3 run reserve … --harness pi|claude|codex|muse|grok --provider <p> --model <id>` (and if the
actual delegated/executed model differs, update it on `mu3 run bind --provider <p> --model <id>`).

**Policy / availability fallback.** If a provider rejects the thread's approval policy (e.g.
Codex refusing `approval_policy: Granular`), retry with `runtimeMode: "auto"` (within your
thread's ceiling) or fall back to another available family for unrequested cross-family checks
(settle the failed run `failed` and reserve a fresh run). Only stop and report when the *user
explicitly requested* a specific provider that is unavailable.

**Remote provider locality (`mule` / remote-worktree).** When the parent thread runs against a
remote workspace via a host-scoped provider instance (e.g. `pi_pi_linuxpc` / `"Pi [linuxpc]"`),
`orchestrator_capabilities` still lists local providers (`codex`, `claudeAgent`, `pi`) that do
**not** share the remote filesystem or remote CLI auth (`gh`, SSH keys). Pick cross-family models
from the **same remote provider instance** unless you are using `remote_workspace` placement with
a plugin.

**Latest version only.** Take the highest version of any model in the catalogue, default-context
id per tier; never an older generation. If a tier is missing, step to that family's next tier
instead (family = lab, e.g. Anthropic, OpenAI, Google, xAI). Avoid `-preview`/`-exp` unless
alone; avoid `-latest` aliases.

## Tiers

Map the live `orchestrator_capabilities` catalogue into four tiers:

| Tier | Examples by family (always pick latest version in catalogue) | Notes |
| --- | --- | --- |
| `cheap` | Anthropic **Haiku**, OpenAI **Luna**, Google **Flash**, Muse **Ember**, Mistral **Small**, Qwen **Flash**, GLM **Flash** | Fast, low-cost scouts and mechanical work |
| `mid` | Anthropic **Sonnet**, OpenAI **Terra**, Google **Hydrogen**, Muse **Spark**, **Grok**, **DeepSeek**, **Kimi**, **GLM**, Mistral **Large**, Qwen **Max / Coder** | Default workhorse for implementation and tests |
| `strong` | Anthropic **Opus**, OpenAI **Sol**, Google **Neon**, Muse **Wonder Full** | Design, root cause, synthesis, and review gates |
| `frontier` | Anthropic **Fable**, OpenAI **Astra**, Google **Carbon** | Fallback after a strong failure or close final call |

## Role → Tier & Effort

| Role | Tier | Family | Effort |
| --- | --- | --- | --- |
| Scouts, watchers, first-pass finders | `cheap` (`mid`/`strong` if a miss costs) | any | `low` |
| Building, routine fixes, tests | `mid` | any | `medium` |
| Design, plans, root cause, synthesis | `strong` | any | `high` |
| Review, refute, judge, audit | author's tier or higher | **another family** (if only one: same tier, fresh context, higher effort) | `high` |
| After a strong failure / close final call | `frontier` (else strongest unused family) | unused family preferred | `high` |

Higher effort is not another family. **No unasked local inference:** do not pick locally
hosted models (Ollama, llama.cpp, localhost endpoints) unless the user explicitly asks for
local inference, and local models never review or gate. When a human is actively waiting,
prefer the fastest good-enough pair (high effort can multiply wall time).

## Record it

Every run records `provider` and `model` on its row, so
`mu3 sql "SELECT kind, provider, model, verdict FROM runs WHERE unit_id=…"` proves cross-family
review in the audit trail.
