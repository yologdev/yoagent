# Retry with Backoff

When an LLM provider returns a transient error — a rate limit (HTTP 429), an overload (503, 529), a gateway error (502, 504) or a network failure — yoagent automatically retries with exponential backoff and jitter. No configuration required; it works out of the box.

## How it works

```
Request → Error? → Retryable? → Wait (backoff + jitter) → Retry → ...
                       ↓ No
                  Fail immediately
```

1. The agent loop calls the provider
2. If the provider returns a retryable error:
   - If a `retry-after` delay was provided (rate limits), use that
   - Otherwise, calculate delay: `initial_delay × multiplier^(attempt-1)` with ±20% jitter
   - Wait, then retry
3. After `max_retries` retries (`max_retries + 1` attempts), the error propagates normally

That is the default. Rate limits can be given a time budget of their own instead of a share of
`max_retries`: see [A separate budget for rate limits](#a-separate-budget-for-rate-limits).

## What gets retried

| Error Type | Retried? | Why |
|------------|----------|-----|
| `RateLimited` (429, and 503 / 529 overloaded) | ✅ Yes | Temporary — provider will accept requests again soon |
| `Network` (and 502 / 504 from a gateway) | ✅ Yes | Transient — connection resets, timeouts, DNS failures, a proxy that could not reach the model |
| `Auth` (401/403) | ❌ No | Permanent — wrong API key won't fix itself |
| `Api` (400, 500, …) | ❌ No | Permanent — a bad request or a server bug fails the same way again |
| `Cancelled` | ❌ No | User-initiated — respect the cancellation |

HTTP 503 ("service unavailable") and 529 (Anthropic's "overloaded") are
`RateLimited` too: the provider is out of capacity for now, and any
`Retry-After` it sends is honoured. An in-stream overload is retried the same
way: Anthropic's `overloaded_error`, a `status` of `UNAVAILABLE`, or a numeric
`code` of 503 / 529. `RateLimited` carries no message, so the server's
explanation is logged at `WARN` when the error is classified.

HTTP 502 ("bad gateway") and 504 ("gateway timeout") are `Network` errors: a
proxy in front of the model could not reach it or gave up waiting, which says
nothing about the request. They are retried with the usual backoff (a
`Retry-After` on them is not read), and the error keeps the status and the
proxy's text, so a failure that never clears ends the turn saying what failed.
An in-stream error with a numeric `code` of 502 or 504 — a router whose
provider is down — is treated the same way. Two exceptions: a body that reads
as a context overflow is still an overflow, and one naming the model's own
deadline (`DEADLINE_EXCEEDED`, Google's 504 for a prompt the model could not
finish in time) stays `Api`, since the same request would fail the same way.
Other 5xx responses stay `Api`.

A gateway timeout can follow a request the provider completed and billed. A
host that would rather not re-send sets `RetryConfig::none()`.

HTTP 429 is always `RateLimited`, even when the body contains a phrase that
would otherwise read as a context overflow. A mid-stream error event is
`RateLimited` when its structured `type`, `code` or `status` is
`too_many_requests`, `no_capacity`, `rate_limit_exceeded`, `rate_limit_error`
or `rate_limit` (Azure OpenAI's peak-load `no_capacity` error is the
motivating case), and is checked before the overflow phrases, so a capacity
error is retried rather than compacting the context.

## Default configuration

```rust
RetryConfig {
    max_retries: 3,          // Up to 3 retry attempts
    initial_delay_ms: 1000,  // 1 second before first retry
    backoff_multiplier: 2.0, // Double the delay each attempt
    max_delay_ms: 30_000,    // Cap at 30 seconds
}
```

With defaults, the retry delays are approximately:
- Attempt 1: ~1s
- Attempt 2: ~2s
- Attempt 3: ~4s

(±20% jitter to avoid thundering herd when multiple agents hit the same provider)

## Configuration

### Using the Agent builder

```rust
use yoagent::agent::Agent;
use yoagent::retry::RetryConfig;

// Default — 3 retries, exponential backoff (recommended)
let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"));

// Custom — more retries, longer initial delay
let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"))
    .with_retry_config(RetryConfig {
        max_retries: 5,
        initial_delay_ms: 2000,
        backoff_multiplier: 2.0,
        max_delay_ms: 60_000,
    });

// Disable retries entirely (rate limits too, unless a rate limit window is set)
let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"))
    .with_retry_config(RetryConfig::none());
```

### Using AgentLoopConfig directly

```rust
use yoagent::agent_loop::AgentLoopConfig;
use yoagent::retry::RetryConfig;

let mut config = AgentLoopConfig::new(provider, "model");
config.retry_config = RetryConfig {
    max_retries: 3,
    initial_delay_ms: 1000,
    backoff_multiplier: 2.0,
    max_delay_ms: 30_000,
};
```

## Rate limit headers

When a provider returns `ProviderError::RateLimited { retry_after_ms: Some(5000) }`, yoagent uses that delay instead of the calculated backoff, capped at `max_delay_ms` so a bad header cannot stall the loop (to make a longer wait in full, set a [rate limit window](#a-separate-budget-for-rate-limits)). This respects the provider's guidance — if Anthropic says "retry after 5 seconds", we wait 5 seconds, not our own estimate.

If no `retry_after_ms` is provided, the exponential backoff kicks in.

A long requested wait (an exhausted quota that resets in an hour, say) is clamped to `max_delay_ms`
and retried, which usually runs into the same limit until the retries are used up. To fail fast
instead, set a maximum wait:

```rust
let agent = Agent::from_config(config)
    .with_max_retry_after(Duration::from_secs(60));
```

A retryable error whose requested wait exceeds it ends the turn at once as `StopReason::Error`,
with an error message naming the wait ("Rate limited: the server asked to wait 3600.0s, longer
than the 60.0s allowed by max_retry_after; not retried") and a `warn!` saying why; no
`ProviderRetry` is emitted for it. A wait equal to the maximum is retried, and so are errors that
name no wait. The setting only decides whether to give up at once: every wait the loop does make
is still capped at `max_delay_ms` (30 s by default), unless a rate limit window is set. Off by
default. Also
`SubAgentTool::with_max_retry_after` and the `AgentLoopConfig::max_retry_after` field.

## A separate budget for rate limits

By default rate limits and network errors share `max_retries`, and they want opposite things. A
rate limit is waited out: the right budget is time, sized by what the server asks. A network error
can cost a whole stalled request each time: the right budget is a small count. Raising
`max_retries` for the first makes the second worse. To separate them, give rate limits a time
window:

```rust
let agent = Agent::from_config(config)
    .with_rate_limit_window(Duration::from_secs(300));
```

With a window set, for each turn:

- Rate limits — every error classified `RateLimited`, see [What gets retried](#what-gets-retried)
  — are retried for up to the window, measured from the turn's first one. They do not use up
  `max_retries`, which then counts network errors only; `RetryConfig::none()` still waits out
  rate limits.
- A wait the server names is made in full, not capped at `max_delay_ms`, when it fits what is left
  of the window. One that does not fit ends the turn at once as `StopReason::Error` ("Rate
  limited: the server asked to wait 120.0s, longer than the 45.0s left of the 300.0s allowed by
  rate_limit_window; not retried").
- A rate limit that names no wait backs off by `initial_delay_ms`, `backoff_multiplier` and
  `max_delay_ms`, counted over the turn's rate limits and at least 100 ms, cut to what is left of
  the window. When the window is used up the turn fails ("Rate limited: still rate limited after
  9 attempts and the 300.0s allowed by rate_limit_window (the provider's reason, if it gave one,
  is in the log)"). A wait of zero is treated as no wait named; without a window it is retried at
  once.
- A wait is made as the server names it, however short: the 100 ms floor is only for a rate limit
  that names none.
- `max_retry_after` still judges each wait first, so the two can bound one wait and the total
  separately.
- There is no fixed total of attempts, so do not show `max_attempts` as one. A `ProviderRetry`
  for a rate limit reports `attempt + 1`, and one for a network error the attempts made plus the
  network retries still allowed; the figure can go down as well as up within a turn. The message
  closing a rate-limited attempt reads `attempt N failed and will be retried: …`, with no "of M".
- The log line is `Provider rate limit (attempt N, within rate_limit_window), retrying in …`.

The window starts when the turn's first rate limit is seen, and the time the requests themselves
take counts toward it: a window of exactly twice the wait a server names has room for one such
wait, not two. It is per turn, so a long run can wait that long more than once.
`ExecutionLimits` are checked between turns, so a turn waiting out a rate limit can outrun
`max_duration` by the window plus the time its requests take. A window of zero never retries a
rate limit. The window covers the loop's model requests; `LlmCompaction`'s summary requests and
the decision backends keep their own retry rule. Off by default. Also
`SubAgentTool::with_rate_limit_window` and the `AgentLoopConfig::rate_limit_window` field.

## Observability

### Events

Each retried attempt is visible on the event stream. If the attempt opened a
message, it is closed with a `MessageEnd` carrying `StopReason::Error` and an
`error_message` of the form `attempt N of M failed and will be retried: …`;
then `AgentEvent::ProviderRetry { attempt, max_attempts, error, delay_ms }`
follows (`attempt` is 1-based, `max_attempts` is `max_retries + 1`; both differ under a
[rate limit window](#a-separate-budget-for-rate-limits)). An attempt
that failed before streaming anything gets only the `ProviderRetry`. The final
failure is never followed by `ProviderRetry`, and only the successful answer
(or the final error) enters history. See
[Messages & Events](messages-events.md#wire-format) for how a client should
read the sequence.

### Append-only consumers

A retried attempt may already have streamed part of its answer before it
failed. A UI can take that text back when it sees the error `MessageEnd` and
the `ProviderRetry` after it. A consumer writing to an **append-only sink**
(stdout on a pipe, a log file, a stream to a client) cannot: without help it
prints the partial text and then the full answer from the retry.

`yoagent::retry::retry_safe_events` wraps the receiver so that each provider
attempt's events are held back until the attempt succeeds:

```rust
use yoagent::retry::retry_safe_events;

let mut rx = retry_safe_events(agent.prompt("hello").await);
while let Some(event) = rx.recv().await {
    // Only the text of attempts that succeeded arrives here.
}
agent.finish().await;
```

- A successful attempt arrives whole: its `MessageStart`, every
  `MessageUpdate` and its `MessageEnd`, all at once when it finishes.
- A retried attempt disappears; only its `ProviderRetry` remains. That
  includes the last one when the run is aborted during the retry's backoff:
  the turn's `Aborted` message then arrives on its own, as a `MessageStart`
  and `MessageEnd` with no deltas.
- An attempt that fails for good arrives as its `MessageStart` and its
  `Error` or `Aborted` `MessageEnd`, without its deltas. The `MessageEnd`'s
  `content` still holds what the attempt produced, so print it from there if
  you want it. (A final failure that streamed nothing is still announced with
  a `MessageStart` and `MessageEnd`, so it arrives the same way.)
- An attempt that is left open (the stream ends, or a retry or another
  attempt starts before it ends) is dropped, never released, and logged.
- Every other event passes through at once, so it can overtake an attempt
  being held. Use one filter per agent's stream; a sender shared by several
  agents would mix their attempts.

It covers this agent's own assistant messages. A sub-agent's text reaches the
parent as `ToolExecutionUpdate`s, which pass through unfiltered, retried text
included.

The trade is latency. Text arrives once per attempt rather than token by
token, so use it for **non-interactive** output, where nobody watches the
tokens arrive. Keep the live stream when your UI can rewind. `RetrySafeEvents`
is the same filter without the spawned task (`push` each event, then
`finish`, which also resets it for another stream), for consumers that
already run their own loop over the events.

### Interactive terminals

A person watching a terminal is better served by live streaming than by
buffering, and a terminal cannot erase the partial text either. For that case,
stop the run instead of letting it retry once text has appeared. Watch for
text or thinking deltas, and call `agent.abort()` when a `ProviderRetry`
arrives after some:

```rust
let mut rx = agent.prompt("hello").await;
let mut streamed = false;
while let Some(event) = rx.recv().await {
    match &event {
        // Only text from the current attempt counts.
        AgentEvent::TurnStart | AgentEvent::MessageStart { .. } => streamed = false,
        AgentEvent::MessageUpdate { delta, .. } => {
            if let StreamDelta::Text { delta } | StreamDelta::Thinking { delta } = delta {
                streamed |= !delta.is_empty();
                print!("{delta}");
            }
        }
        AgentEvent::ProviderRetry { error, .. } if streamed => {
            eprintln!("\n[stopped: {error}]");
            agent.abort();
        }
        _ => {}
    }
}
agent.finish().await;
```

The backoff races cancellation, so an abort that lands during it ends the
turn at once and no retry request is sent. The turn's message (in `AgentEnd`
and in history) carries `StopReason::Aborted`. No attempt streamed it, so it
arrives on its own after the `ProviderRetry`, as a `MessageStart` and an
`Aborted` `MessageEnd` with no deltas. Its `content` holds the text the failed
attempt had streamed (what was on screen when the user aborted), so the
history keeps it. That holds when the consumer reacts within
the backoff, which by default is about a second. A very short backoff (a small
`Retry-After`, or a tiny `initial_delay_ms`) can let the retry start first;
the abort then cancels it in flight (possibly after the provider began
billing) and the turn ends `Aborted`, unless the retry already finished.

An error that arrives before any text still retries as usual, for example a
rate limit or a refused connection. The user sees the partial answer and the
error, and decides whether to try again.

### Logs

Retry attempts are also logged via `tracing` at the `WARN` level:

```
WARN Provider error (attempt 1/3), retrying in 1.1s: Rate limited, retry after 1000ms
WARN Provider error (attempt 2/3), retrying in 2.3s: Rate limited, retry after 2000ms
```

Subscribe to tracing events in your application to surface these in your UI:

```rust
use tracing_subscriber;

// Simple stderr logging
tracing_subscriber::fmt::init();

// Or filter to just retries
tracing_subscriber::fmt()
    .with_env_filter("yoagent::retry=warn")
    .init();
```

## Design notes

- **Retry lives in the agent loop**, not inside individual providers. `RetryConfig` plus two opt-in loop settings (`max_retry_after`, `rate_limit_window`) control all of it.
- **Jitter** prevents thundering herd: when many agents hit a rate limit simultaneously, jitter spreads their retries so they don't all retry at the same instant.
- **Cancellation is respected**: cancelling during a retry's backoff ends the turn at once, with no further request. The turn's message carries `StopReason::Aborted`, and `on_error` is not called.
- **No retry on API errors**: a malformed request will fail the same way every time. Retrying wastes time and tokens.
