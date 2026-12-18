# Model Pricing

yoagent reports what a run cost (`Agent::session_cost_usd`, `SessionStats`,
the `llm_stream` span's `cost_usd`) from the `CostConfig` on
`ModelConfig::cost`. This page covers where those rates come from.

Each model is priced at its own rates: a sub-agent's turns at the sub-agent's
model (`SessionStats::sub_agents`), `LlmCompaction`'s summaries at the
summarization model (`SessionStats::compaction`), decision-model requests at the
decision model (`SessionStats::decision`), and the model calls extensions make
outside the run's own turns at whatever model each one reports through
`RunContext::spend_handle` (`SessionStats::extensions`, an `ExtensionSpend`;
`Agent::extension_spend()`). `SessionStats::total_cost_usd()` and
`Agent::total_cost_usd()` add them all, and are `None` when any part with
non-zero usage has no price.

## Enabling pricing

**yoagent bundles no prices, and nothing is priced by default.** Every
constructor leaves `ModelConfig::cost` at `None`, so costs read as *unpriced*:
`session_cost_usd()` and `total_cost_usd()` return `None`,
`SessionStats::is_unpriced()` is true, `Budget::for_model` returns `None`, and
the decision presets (`jev()`, `clef*()`, `gpt_6_luna()`) report no cost. Only
models you run for free stay priced at $0 (`DecisionModel::local`, a loopback
`DecisionModel::logprobs`, or a `cost` of zero rates you set yourself).

Earlier releases compiled a price snapshot into the crate
(`prices::enable_bundled()`). It was removed: a rate compiled into a release
goes stale when a vendor reprices, and nothing in the crate can notice. Prices
now come from data you choose and keep current.

Install prices **once per process, before building configs**. There are two
ways.

Fetch a live table (native only):

```rust
use yoagent::provider::{prices, PriceSource};

// Fetch models.dev now and install it. If the fetch fails, nothing is
// installed and costs read as unpriced.
let live = prices::enable_live(&PriceSource::ModelsDev).await;
if let Some(e) = live.origin.fetch_error() {
    tracing::warn!("price fetch failed ({e}); costs will read as unpriced");
}
```

Or install your own table (every target, offline):

```rust
use yoagent::provider::prices::global;
use yoagent::provider::PriceTable;

let report = global::install_override(PriceTable::from_json_str(
    r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5":
        {"input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 2.5}}}}"#,
)?);
```

The numbers above are examples. Take yours from the vendor's pricing page.

| Function | Network | Targets | What it installs |
|----------|---------|---------|------------------|
| `prices::enable_live(&source)` | one request, now | `native` | the fetched table; nothing if the fetch fails |
| `prices::enable_live_cached(&source, path, CacheOptions)` | only when the cache is stale | `native` | as `enable_live`, through a cache file (see [Caching](#caching)) |
| `global::install_override(table)` | none | all, wasm32 included | your table, as the user layer |
| the `YOAGENT_PRICES` file | none | native | your table, as the user layer, with no code |
| `global::install_fetched(table)` | none | all | a table you fetched yourself, as the fetched layer |

The live functions return a `LivePrices` report: `changes` (what changed in
the resolved table, every entry, including providers no constructor reads)
plus the fetch's `origin`, `skipped`, `ignored_fields` and `cache_problem`.
`live.is_unavailable()` is true when the fetch failed and no usable cache
existed: that call installed nothing. It is also logged at `warn`. There is
no fallback table.

All of these affect configs built **afterwards**; re-price the ones you hold
with `config.reprice()` / `agent.reprice()`. `global::pricing_enabled()` says
whether any price is in effect.

Each layer prices exactly the models it lists. A model the tables in effect do
not list stays unpriced, and a first-party lookup that misses logs a warning
once per model.

On wasm32 there is no `enable_live*`. Install your own table with
`global::install_override(PriceTable::from_json_str(json)?)`, or fetch one
with `PriceTable::fetch` and pass it to `global::install_fetched(table)`.

An app that shows costs needs one of these calls at startup.

yoagent **never makes a network request for prices unless you call a
function that says it does** (`enable_live*`, `PriceTable::fetch*`).

## The data file

A price table is one JSON document. It is the format of your own table
(`install_override`, `YOAGENT_PRICES`, `PriceSource::Url`), of the cache
files, and what models.dev data is mapped into. It is keyed by
`ModelConfig::provider`, then by `ModelConfig::id`:

```json
{
  "schema": 1,
  "providers": {
    "anthropic": {
      "claude-opus-5-5": {
        "input": 4.0,
        "output": 20.0,
        "cache_read": 0.2,
        "cache_write": 5.0,
        "note": "Cache hits bill at 0.05x input ...",
        "source": "https://platform.claude.com/docs/en/about-claude/pricing",
        "verified": "2026-09-25"
      }
    },
    "openai": {
      "gpt-6-sol": {
        "input": 2.0,
        "output": 10.0,
        "cache_read": 0.2,
        "cache_write": 2.5,
        "tiers": [
          {
            "above_prompt_tokens": 272000,
            "input": 4.0,
            "output": 15.0,
            "cache_read": 0.4,
            "cache_write": 5.0
          }
        ],
        "source": "https://developers.openai.com/api/docs/pricing",
        "verified": "2026-09-25"
      }
    }
  }
}
```

| Field | Meaning |
|-------|---------|
| `schema` | Format version. This release reads `1` and rejects anything else. |
| `input`, `output` | USD per million tokens. Required. |
| `cache_read`, `cache_write` | USD per million cached / cache-written prompt tokens. Omitted or `0` bills at the band's input rate (see [the zero-rate rule](../reference/configuration.md#costconfig)). |
| `tiers` | Context tiers: above `above_prompt_tokens` prompt tokens the whole request bills at the tier's rates. Strictly ascending. |
| `cache_write_at_input` | The vendor has no cache-write premium and the entry states `cache_write` as the input rate. Validated: every band's `cache_write` must equal its `input`. |
| `note` | A caveat, e.g. a rate the vendor page does not state itself. |
| `source` | The vendor page the rates were checked against — the authority. |
| `verified` | The date (`YYYY-MM-DD`) they were checked. |
| `absent_upstream` | Why models.dev lacks this model, and when that was checked. Metadata for whoever audits the table. |
| `context_window`, `max_output` | The model's limits, as a pair (see [Limits](#limits)). |

`note`, `source`, `verified` and `absent_upstream` are for the people who
keep the table. Nothing bills from them.

**Anthropic cache writes:** yoagent places only 5-minute cache breakpoints,
so an Anthropic entry's `cache_write` should be the 5-minute write rate, not
the 1-hour one.

Parsing validates every entry, through the one choke point
`PriceTable::insert` (and `PriceEntry::validate`, which you can call
yourself):

- provider and model ids are non-empty;
- rates are finite and non-negative;
- tier thresholds are above zero and strictly ascending;
- `verified` is a `YYYY-MM-DD` date;
- a `cache_write_at_input` flag agrees with the rates.
- limits, when stated, come as a pair, above 0, `max_output` no larger than
  `context_window`.

**Unknown fields** depend on who maintains the data:

- **Strict**, for data people maintain by hand: `PriceTable::from_json_str`,
  `from_path`, the `YOAGENT_PRICES` file and `PriceSource::Url`. An unknown
  field is `PriceError::UnknownField`, so a misspelled `"cache_reed"` is an
  error, not a silently unpriced cache. It may also mean the data was written
  for a newer yoagent; the error says to upgrade or remove the field.
- **Lenient**, for the `fetch_cached` cache, which a newer release may have
  written: unknown fields are ignored, logged at `warn` and returned to you
  (`CachedPrices::ignored_fields`).

### Format evolution

- A field that **changes what is billed** (a new rate, a new kind of tier)
  **bumps `schema`**. An older yoagent then rejects the file with
  `PriceError::UnsupportedSchema`, rather than billing without the field.
- A **metadata-only** field (like `note`) does **not** bump `schema`. Older
  releases ignore it in a cache file.

A test pins the set of field names to the schema version. Changing the set
fails CI until someone decides which of the two cases it is.

In code a table is a `PriceTable`, plain data:

```rust
use yoagent::provider::PriceTable;

let mine = PriceTable::from_path("my-prices.json")?; // or from_json_str
let opus = mine.cost("anthropic", "claude-opus-5-5"); // Option<CostConfig>
for (provider, id, entry) in mine.iter() {
    println!("{provider}/{id}: ${}/M in, verified {:?}", entry.cost.input_per_million, entry.verified);
}
let fixes = PriceTable::from_json_str(json)?;
let combined = mine.layered(&fixes);                  // fixes win per (provider, id)
println!("{}", combined.to_json());                   // back to the same format
```

`PriceError` is `Clone` and `#[non_exhaustive]`. `Json`, `Io` and `Http`
errors name the file or URL they came from.

### Decision-model keys

The decision presets (feature `decision`) look their price up under their own
provider keys, by the model id the API reports:

| Preset | Key |
|--------|-----|
| `DecisionModel::jev()` | `typesafe/<reported id>`, e.g. `typesafe/jev-1.13.0` |
| `DecisionModel::clef(..)` / `clef_flash(..)` | `cloudflare/clef` / `cloudflare/clef-flash` |
| `DecisionModel::gpt_6_luna()` | `openai-decisions/gpt-6-luna` (not the chat model's `openai/gpt-6-luna`) |

models.dev lists none of them, so they are unpriced unless your own table
does:

```json
{ "schema": 1, "providers": {
  "cloudflare": { "clef": { "input": 0.24, "output": 0.0 },
                  "clef-flash": { "input": 0.09, "output": 0.0 } },
  "typesafe": { "jev-1.13.0": { "input": 0.042, "output": 0.0 } },
  "openai-decisions": { "gpt-6-luna": { "input": 0.1, "output": 0.0 } } } }
```

These are example numbers. Check the vendor's page and keep them current
yourself. `DecisionModel::with_cost` sets a rate on one handle instead.

## Limits

Limits, unlike prices, **are bundled**. yoagent carries the context window
and the most output tokens of the models listed in
[`src/provider/limits.json`](https://github.com/yologdev/yoagent/blob/main/src/provider/limits.json)
(today the Claude models — the named presets' and Opus 4.5, 4.6 and 4.7 —
and DeepSeek's `deepseek-flash` and `deepseek-v4-pro`).
They apply whether or not any price is installed: a wrong limit costs no
more than the generic guess it replaces. The file holds limits only, no
rates.

A first-party constructor uses them:
the context window, and `max_tokens` as half of `max_output`, at most 64,000
(the presets' rule), but never below the provider's own default unless that
exceeds `max_output`. So a model with no named preset gets its real limits
from one data row instead of a new constructor and a release.

`ModelLimits::of` reads what yoagent knows about a model — to warn before a
`max_tokens` the API would reject, for example:

```rust
use yoagent::provider::ModelLimits;

let limits = ModelLimits::of("anthropic", "claude-haiku-4-5");
let most = limits.map(|l| l.max_output); // Some(64_000)
```

It returns the model's own `context_window` and `max_output`, not a config's
`max_tokens`, and `None` when nothing states them.

(For a preset's row the derived limits equal the preset's own, so
`ModelConfig::anthropic("claude-sonnet-5", ..)` and `claude_sonnet_5()`
agree on them.)

A price table entry may state limits too, as a pair:

```json
"claude-opus-4-6": {
  "input": 5.0, "output": 25.0, "cache_read": 0.5, "cache_write": 6.25,
  "context_window": 1000000, "max_output": 128000
}
```

- **Precedence:** a user table (`install_override`, `YOAGENT_PRICES`) wins,
  then the bundled limits (checked against the vendor), then a fetched table
  — fetched limits only fill models the bundled data does not list, so an
  error upstream cannot replace a checked row. An entry without limits does
  not hide a lower layer's: it passes to the next. `ModelLimits::of` answers
  in the same order. models.dev's `limit.context` / `limit.output` are
  mapped when they make sense (above 0, output no larger than the context);
  others are dropped (the model keeps its price) and logged at `debug`.
- A named preset's own limits win over all of these. Limits are read when a
  config is built; `reprice` leaves them alone.
- Only the first-party constructors read limits on their own. For a gateway
  or custom endpoint, `config.with_limits_from(&table)` applies the entry's
  limits to that one config, a preset's included (see
  [Re-pricing a config](#re-pricing-a-config)).
- Validation: both or neither, above 0, `max_output` no larger than
  `context_window`. They do not change what is billed, so they did not bump
  `schema`. A release older than these fields refuses a hand-kept file that
  states them with `UnknownField` — copy only the fields that release knows
  into such a file.

## Which constructors are priced

Constructors look `(provider, id)` up in the process-wide table **when the
config is built**. Until the process installs prices (above) the table is
empty and every lookup is `None`. Once it has:

- **Named presets** (`claude_fable_5`, `claude_fable_5_1`, `claude_fable_5_2`, `claude_opus_5_5`,
  `claude_opus_5`, `claude_opus_4_8`, `claude_sonnet_5`, `claude_sonnet_5_5`,
  `claude_sonnet_4_6`, `claude_haiku_5_5`, `claude_haiku_4_5`, `gpt_5_5`,
  `gpt_6_astra`, `gpt_6_sol`, `gpt_6_1_sol`, `gpt_6_1_terra`, `gpt_6_luna`,
  `gemini_4_carbon`, `gemini_4_neon`, `gemini_4_hydrogen`, `gemini_4_argon`, `gemini_3_8_flash`, `gemini_3_6_flash`,
  `gemini_3_5_flash_lite`, `gemini_3_1_flash_lite`, `gemini_3_flash_preview`,
  `gemini_2_5_flash_lite`,
  `gemini_3_1_pro_preview`, `grok_4_7`, `mistral_large_4`,
  `glm_5_3`, `glm_5_3_flash`, `glm_5_3_flashx`, `qwen_3_8_max`,
  `qwen_3_8_flash`, `qwen_3_8_omni_flash`) look their own id up, like the
  generic constructors below. A preset sets the model's limits and behaviour;
  it carries no rate.
- **Generic first-party constructors** — those whose provider is in
  `PRICED_PROVIDERS`: `anthropic`, `openai` and `openai_responses` (both use
  provider `openai`), `google`, `xai`, `groq`, `deepseek`, `mistral`, `zai`,
  `minimax`, `qwen`, `meta` — return `Some` when the table lists the id and
  `None` otherwise. `ModelConfig::anthropic("claude-sonnet-5", ..)` is priced
  exactly like `claude_sonnet_5()`. Each id is priced by its own entry, so an
  id the table does not list (Meta's far cheaper contributor tier, say) is
  unknown rather than billed at another id's rate.
- **Gateways and custom endpoints** — `custom`, `openai_compat`, `local`,
  `ollama`, `opencode_zen`, `opencode_go`, `mock`, and the Bedrock and
  OpenRouter configs `ModelConfig::preset("bedrock" | "openrouter", ..)`
  builds — are always `None`, even for an id the table lists. A gateway's
  bill is not the vendor's list price.

`None` means **unknown**, never free. Set `config.cost` yourself for a model
the table does not list.

**DeepSeek needs your own table.** DeepSeek bills half its peak rate
off-peak: every hour except 01:00–04:00 and 06:00–10:00 UTC on weekdays,
about 79% of the week. A `CostConfig` has no time of day, and models.dev
lists only one of the two rates, so the models.dev mapping skips DeepSeek's
models: after `enable_live*` they are still unpriced. State the rate to bill
at in your own table (`install_override` or `YOAGENT_PRICES`, below). The
peak rate is the upper bound: off-peak, costs then read up to twice the bill,
and a `Budget` stops early rather than late.

```json
{ "schema": 1, "providers": { "deepseek": {
  "deepseek-flash":  { "input": 0.3,  "output": 1.2,  "cache_read": 0.006, "cache_write": 0.3 },
  "deepseek-v4-pro": { "input": 1.32, "output": 3.96, "cache_read": 0.044, "cache_write": 1.32 } } } }
```

These are example numbers; check DeepSeek's pricing page. Each model needs
its own entry, and `cache_write` is stated as the input rate: DeepSeek
reports no cache-write tokens.

## Overriding prices at runtime

Constructors read a process-wide **resolved table**, managed by the
`yoagent::provider::prices::global` module. It is built in layers, highest
precedence first:

| # | Layer | Set by |
|---|-------|--------|
| 1 | User override | `global::install_override(table)`, or the file named by `YOAGENT_PRICES` |
| 2 | Fetched | `prices::enable_live*`, or `global::install_fetched(table)` — see [Live sources](#live-sources) |

With no layer, the table is empty and nothing is priced. Each layer alone
prices exactly the models it lists.

A `cost` you set on a config yourself wins over every layer, because only
constructors read them. But `config.reprice()` and `config.with_prices()`
overwrite it (see [Re-pricing a config](#re-pricing-a-config)).

The user layer replaces **whole entries** per `(provider, id)`. An override
file may be partial: it overrides exactly the models it lists. An entry it
lists replaces the fetched entry entirely, so a rate it omits is not
inherited — a missing cache rate bills at the input rate.

```rust
use yoagent::provider::prices::global;
use yoagent::provider::{ModelConfig, PriceTable};

// At startup, before building any config:
let report = global::install_override(PriceTable::from_path("prices.override.json")?);
for c in &report.changes {
    tracing::info!("price override: {c}"); // e.g. "anthropic/claude-sonnet-5: input 2 -> 1.8, ..."
}

let config = ModelConfig::claude_sonnet_5();   // priced from the override
// Models the override does not list stay unpriced unless a fetched table
// under it lists them (`prices::enable_live`).
```

Or, with no code change:

```text
YOAGENT_PRICES=/etc/myapp/prices.json ./myapp
```

### What `install_override` reports

The whole install holds one lock and returns an `OverrideReport`
(`#[must_use]`), computed by comparing the resolved table before and after:

- `changes`: the models the new override prices differently. Entries no
  constructor reads are excluded.
- `reverted`: models whose price changed because a previous user layer listed
  them and this one does not. They revert to the fetched price, or become
  unpriced.
- `inert`: entries whose provider nothing looks up — not in
  `PRICED_PROVIDERS`, and (with the `decision` feature) not a decision price
  key (`typesafe`, `cloudflare`, `openai-decisions`). Only `with_prices` reads
  them. A gateway name like `openrouter` or `opencode-zen` is the typical
  case.
- `warnings`: everything below, also logged at `warn`.

An entry replaces the lower entry whole, and the mistakes that makes easy
are warned about:

- **Inert entries**, as above.
- **Dropped tiers.** The entry has no context tiers, but the fetched entry
  it replaces had some. Every request then bills at the base rates.
- **Unset cache rate.** The entry leaves a cache rate unset, so it bills at
  the input rate, where the replaced entry set one.
- **Replacing a user layer**, especially one loaded from `YOAGENT_PRICES`.
  `install_override` replaces the layer; it never merges into it.

`global::clear_override()` removes the user layer. `global::resolved()`
returns a snapshot of what a constructor would use now.

### `YOAGENT_PRICES`

- It is read **once**, the first time anything touches the process-wide
  table. Unset or empty means no file.
- It is honoured with nothing else installed, and then prices exactly the
  models it lists; everything else stays unpriced unless the process also
  calls `enable_live*` (or installs a fetched table).
- A missing, unreadable or invalid file does not panic. It is logged with
  `tracing::warn!` and ignored, and no user layer is installed.
- The outcome is visible to the host, not just in the log:
  `global::env_override_status()` returns an `EnvOverride`:
  - `Unset`: the variable was unset or empty;
  - `Loaded { path, entries, warnings }`: the file loaded. Nothing is
    under it when it loads, so the only warning it can carry is the one
    for entries no constructor reads;
  - `Rejected { path, error }`: the file was ignored.

  A host that would rather fail than run on prices it did not ask for can
  check this at startup. `global::load_env_override()` reads and strictly
  parses the file right away and returns
  `Result<Option<PriceTable>, PriceError>`.
- On wasm32 there are no environment variables or files: `YOAGENT_PRICES` is
  always `Unset` and `PriceTable::from_path` fails. Install an override with
  `global::install_override(PriceTable::from_json_str(json)?)` instead.
- This crate's own unit tests never read `YOAGENT_PRICES`. Integration tests
  and doctests that assert prices call `global::clear_override()` first, and
  the suite passes with the variable set.

### Constructors resolve when they run

A config built before an install keeps the price it was built with. Install
prices first and build configs afterwards, or re-price what you already
hold: `config.reprice()`, `agent.reprice()`, or `SubAgentTool::reprice()`
(builder-style, before the tool is registered).

## Live sources

yoagent **never fetches prices on its own**. When you ask —
`prices::enable_live(&source)` / `enable_live_cached`, which also install the
result, or `PriceTable::fetch(&source)`, which only returns it — it downloads
a table from a `PriceSource`:

| Source | What it is | Parsed |
|--------|------------|--------|
| `PriceSource::ModelsDev` | [models.dev](https://models.dev/api.json), mapped into this format. Covers thousands of models. | mapped |
| `PriceSource::ModelsDevAt(url)` | A models.dev-format document elsewhere (a mirror, a pinned copy). | mapped |
| `PriceSource::Url(url)` | Any URL serving this crate's format — typically a file you maintain. | strictly |

`PriceTable::fetch_with(&source, FetchOptions)` takes a timeout (default
10 s: `FetchOptions::new().with_timeout(..)`; a per-request timeout, so it also
applies on wasm32) and returns a `FetchReport`:

- `table`: the fetched prices;
- `skipped`: every model a models.dev source listed but could not map, and
  why (`SkippedModel`);
- `ignored_fields`: always empty for a fetch today (a `Url` is parsed
  strictly, models.dev data is mapped); only a cache file is parsed
  leniently.

`PriceTable::from_models_dev_json_report` returns the same report for a
document you already have.

### Caching

`PriceTable::fetch_cached(&source, path, CacheOptions)` wraps a fetch in a
cache file. It never fails. `CacheOptions::new()` defaults to refetching
after a day (`max_age`), accepting a stale cache at most a week old when
offline (`max_stale`), and a 10 s timeout. Each has a `with_*` setter.
`fetch_cached` needs the default `native` feature (its disk cache); on wasm32
use `PriceTable::fetch` / `fetch_with`.

`prices::enable_live_cached(&source, path, CacheOptions)` is this plus the
install, in one call. By hand:

```rust
use yoagent::provider::prices::global;
use yoagent::provider::{CacheOptions, PriceSource, PriceTable};

let prices = PriceTable::fetch_cached(
    &PriceSource::ModelsDev,
    cache_dir.join("yoagent-prices.json"),
    CacheOptions::new(),
)
.await;
if let Some(e) = prices.origin.fetch_error() {
    tracing::warn!("price refresh failed ({e}); using {:?}", prices.origin);
}
if prices.origin.is_unavailable() {
    tracing::warn!("no prices: costs will read as unpriced");
} else {
    let changes = global::install_fetched(prices.table);
    for c in changes.iter().filter(|c| c.before.is_some()) {
        tracing::info!("price changed: {c}");
    }
}
// ...then build configs.
```

The result is a `CachedPrices`. Its `origin` says where the table came from
and carries only the data that makes sense for that origin:

1. **`Cache { age }`.** A cache of this source younger than `max_age` was
   used without a request.
2. **`Fetched { cache_write_error }`.** The source was fetched and the cache
   rewritten, in this crate's format, recording the source URL. If the write
   failed, the table is still good and the error is here.
3. **`StaleCache { age, fetch_error }`.** The fetch failed, so an expired
   cache no older than `max_stale` was used.
4. **`Unavailable { fetch_error }`.** The fetch failed and no cache was
   usable: there are no prices. The table is **empty**; there is nothing to
   fall back to. `origin.is_unavailable()` tests for it.

`CachedPrices` also carries `skipped` and `ignored_fields` (as in
`FetchReport`) and `cache_problem`: a cache file that existed but could not
be used. A `CacheProblem` is one of:

- `Unreadable`: the file could not be read;
- `Invalid`: the file is not a valid price cache;
- `SourceMismatch { cached, expected }`: the file caches another source.

Every cache problem is also logged at `warn`; only a *missing* file is
silent.

Some edge cases:

- **Unknown age.** A cache whose modification time is in the future, or
  unavailable, is never fresh. It serves as a stale fallback only when
  `max_stale` is `Duration::MAX`.
- **One path per source.** A cache of a different source is a miss, not a
  hit, so sharing a path just refetches.

### Installing: replace or only add

`global::install_fetched(table)` is
`global::install_fetched_with(table, InstallPolicy::ReplaceAll)`. It replaces
the fetched layer, and prices exactly the models the table lists. Replacing a
non-empty fetched layer is logged at `warn`.

`InstallPolicy::AddOnly` merges into the current fetched layer only the
models it does not list yet. A second source can then extend coverage
without replacing a fetched price already in effect.

Both are `#[must_use]`. They return `Vec<PriceChange>`, computed against the
fetched layer **before** the call. So a model the previous fetched layer
listed and the new one does not shows up too, with `after: None`. A change
the user layer overrides is still reported, marked `shadowed: true`: it does
not change what is billed until the override is cleared.

`global::clear_fetched()` removes the fetched layer.

### Trust

An installed table is what every cost figure is computed from. yoagent has
no table of its own to check it against, so pick a source you trust for the
models you use.

- **`Url`** is yours. It is parsed strictly, so a typo is an error.
- **`ModelsDev` is community-maintained and not authoritative.** It has been
  provably wrong before — it mis-stated Claude context-tier data and DeepSeek
  V4 Pro's price. Where a rate matters, put the rate you pay in your own
  table: the user layer wins over the fetched one. The mapping is
  conservative:
  - A model whose cost carries structure `CostConfig` cannot express is
    **skipped**, not approximated. That covers a separate reasoning rate, a
    non-context tier and an unknown key — and DeepSeek's models, priced by
    time of day (they are reported as skipped, without a warning).
  - A skipped model that yoagent has a named preset or bundled limits for is
    **named in a `warn` log**. It is unpriced unless your own table lists it.
  - Audio rates are ignored.
  - Provider keys are models.dev's own, with two renames to this crate's
    names: `alibaba` becomes `qwen`, and `opencode` becomes `opencode-zen`.
  - A document from which nothing maps is an error, never an empty table.
  - A vendor promotion shows as whatever models.dev lists that day, and a
    cache fetched before a promotion ends keeps that rate until refetched.

`fetched.changes_from(&global::resolved())` lists where a fetched table
differs from the prices in effect, without installing anything. Use it to
decide whether to install at all.

## Re-pricing a config

There are two ways to re-price a config you already built, and they differ
on purpose.

**`config.reprice()`** repeats the constructor's own lookup against the
process-wide table **now**. Use it for configs built before an override or a
fetched layer was installed. `Agent::reprice()` and `SubAgentTool::reprice()`
do the same for the config they hold; `Agent::reprice()` also re-prices an
`LlmCompaction` summarizer (`LlmCompaction::reprice()`).

While any price is in effect, a first-party lookup that misses logs a warning
once per model: it is unpriced until your table lists it.

- The result is exactly what the constructor would set today, **including
  `None`** when the model is no longer listed.
- **A `cost` you assigned yourself is replaced.**
- It acts only on configs built by a first-party constructor that looks
  prices up — the named presets and `anthropic`, `openai`,
  `openai_responses`, `google`, `xai`, `groq`, `deepseek`, `mistral`, `zai`,
  `minimax`, `qwen`, `meta` — and only while their `provider` is still in
  `PRICED_PROVIDERS`.
- Gateways, custom endpoints, configs deserialized from disk and configs
  whose `provider` you changed are returned unchanged.

```rust
let config = ModelConfig::claude_sonnet_5();  // built before the override: unpriced
let _ = global::install_override(mine);
let config = config.reprice();                // now priced from the override
```

**`config.with_prices(&table)`** re-resolves one config against a table you
hold, without touching any global state.

- A model the table lists gets its rates, replacing any `cost` you set.
- A model it does not list **keeps its current cost**: `with_prices` never
  clears a price.
- It needs no process-wide install: the table you pass is all it reads.
- It applies to **any** config, gateways and custom endpoints included. It
  looks them up under their own `provider`, such as `opencode-zen`: calling
  it is you saying what you pay there.

```rust
let mine = PriceTable::from_json_str(r#"{"schema": 1, "providers": {
    "anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0,
                                      "cache_read": 0.18, "cache_write": 2.25}}}}"#)?;
let config = ModelConfig::claude_sonnet_5().with_prices(&mine); // your negotiated rate
```

**`config.with_limits_from(&table)`** does the same for the limits. `with_prices`
copies only the rates, so a gateway config keeps the generic defaults
(`openai_compat`: a 128,000-token window, `max_tokens` 4,096) unless you set
them, or the table states them and you call this.

- An entry that states `context_window` and `max_output` sets the config's
  `context_window`, and `max_tokens` by the constructors' rule: half the
  model's most output, at most 64,000. A higher `max_tokens` already on the
  config is kept, up to the model's most output. A lower one is raised, so
  lower `max_tokens` yourself after the call, not before.
- A model the table does not list, or lists without limits, leaves the config
  as it is.
- Like `with_prices`, it reads only the table you pass and applies to any
  config under its own `provider`.

```rust
let table = PriceTable::fetch(&PriceSource::Url(gateway_table_url)).await?;
let config = ModelConfig::openai_compat(base_url, "big-model", "my-gateway", OpenAiCompat::default())
    .with_prices(&table)
    .with_limits_from(&table);
```

So a gateway that serves a table in this format gives its users both prices
and limits, with no yoagent release to wait for.

## Keeping the data honest

yoagent ships no rates, so there is no price data in the crate to audit. The
rates are yours: note each entry's `source` and `verified` date, and recheck
them when a vendor reprices.

What the crate does ship is checked:

- **Limits.** `tests/limits_audit.rs` compares every row of
  `src/provider/limits.json` with [models.dev](https://models.dev). It runs
  offline in CI against a checked-in slice of models.dev, and live before a
  release:

  ```text
  cargo test --all-features --test limits_audit -- --ignored --nocapture
  ```

  models.dev is community-maintained, so a mismatch sends a human to the
  row's `source`; the audit never edits the file.
- **Presets.** `tests/preset_limits_test.rs` pins every named preset's
  context window and `max_tokens`.
- **The models.dev mapping.** `tests/price_fetch_test.rs` tests the mapping
  offline, and has a live check that models.dev still maps
  (`-- --ignored`).

`tests/fixtures/prices.json` is a test fixture of plausible rates. It is not
maintained and not an authority; do not copy rates from it.
