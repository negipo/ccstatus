# ccstatus

## Before committing

Run all of the following and make sure they pass:

```bash
cargo fmt
cargo test
cargo clippy --all-targets -- -D warnings
```

## After changing behavior

Keep the status line example and its annotations in `README.md` in sync with the output.
