# Contributing

Reports of what broke are the most useful thing right now: the statement, what you got, and what MySQL gives. A small script that shows it is even better.

For a change to the code:

1. Open an issue first if it's more than a fix.
2. Add a test that fails without your change. Then break your change on purpose in a likely way and see that a test notices.
3. Run both:

```
cd engine
cargo test --release --features server --locked
CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_TARGET_DIR=target/checked cargo test --release --features server --locked
```

A claim about speed needs a run of [bench/](bench/README.md) on a server, before and after.

What you send in is under the Apache 2.0 license, as the rest is.
