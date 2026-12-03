# ccstatus

A status line formatter for Claude Code. Reads StatusJSON from stdin and outputs a fixed-layout status line.

```
3f9a8c2e-... | Fable5.1(high) ctx:49% 5h(~1h23m):58% 7d(~2d5h30m):68% fable(~2d5h30m):88% | ~/src/github.com/negipo/ccstatus main:MS? | prod/ap-northeast-1
|              |              |       |              |                |                     |                                |    |     |
|              |              |       |              |                |                     |                                |    |     AWS Profile/Region
|              |              |       |              |                |                     |                                |    status
|              |              |       |              |                |                     |                                branch
|              |              |       |              |                |                     git root dir (~ abbreviated)
|              |              |       |              |                model-scoped weekly rate limit usage (e.g. Fable) with remaining time until reset
|              |              |       |              7-day rate limit usage with remaining time until reset
|              |              |       5-hour rate limit usage with remaining time until reset
|              |              context window usage
|              model name with reasoning effort level (effort is omitted when the model does not support it)
session id
```

The remaining time until reset is only displayed when usage exceeds 50%, formatted like `1h23m` or `2d5h30m` (leading units are omitted when zero).

## Model-scoped weekly limit

Claude Code does not pass the model-scoped weekly limit (e.g. Fable) to the status line input, so ccstatus reads it from the usage snapshot that Claude Code keeps in `~/.claude.json` (directly under `CLAUDE_CONFIG_DIR` when it is set).

When the snapshot is older than 10 minutes (30 minutes while usage is 50% or below), ccstatus starts `claude -p /usage --safe-mode --no-session-persistence --model haiku` in the background to refresh it. `/usage` is handled as a command, so normally no model is called and no usage quota is consumed. `--model haiku` is a safeguard for the case where it is not. The refresh is started at most once every 5 minutes, tracked by `~/.cache/ccstatus/usage-refresh.stamp`.

The refreshed value appears from the next render. A snapshot older than 1 hour is not displayed. Nothing is done when the stdin has no `rate_limits`.

This relies on undocumented Claude Code behavior; if it changes, this item stops being displayed (verified with Claude Code 2.1.335).

## Installation

Requires the Rust toolchain.

```bash
cargo install --git https://github.com/negipo/ccstatus
```

To install from a local clone:

```bash
git clone https://github.com/negipo/ccstatus.git
cd ccstatus
cargo install --path .
```

Make sure `~/.cargo/bin` is in your PATH.

## Claude Code Configuration

Add the following to `~/.claude/settings.json`:

```json
{
  "statusLine": {
    "type": "command",
    "command": "ccstatus",
    "padding": 0
  }
}
```
