# Contributing

Bug reports, feature requests, ideas, and pull requests are all welcome.

## Bugs and feature requests

[Open an issue](https://github.com/johnthreekay/Ryokan/issues/new/choose) and pick the bug report or feature request form. For bugs, include your Ryokan version and the logs from when it happened. If Ryokan grabbed the wrong release or skipped the right one, add the release's full title too, since that's mostly what Ryokan goes by.

If you need help setting something up, or if you're not sure if something's a bug, ask in [Discussions](https://github.com/johnthreekay/Ryokan/discussions) instead.

## Security

See [SECURITY.md](SECURITY.md).

## Making a change

Small fixes don't need an issue, so just open a pull request. For anything bigger, open an issue first so we can work out the design before you start writing code.

[ARCHITECTURE.md](ARCHITECTURE.md) explains how the code fits together. Read the part about seasons and episodes even if your change is small, because Ryokan counts them differently than you'd expect.

Start from `dev` and open your pull request against it, since `main` only changes for releases. [Build from source](https://johnthreekay.github.io/Ryokan/docs/from-source/) lists what you need to install before running:

```sh
cargo run
cargo t
```

`cargo run` starts Ryokan at <http://localhost:8978> and keeps its data in `./data`. If you already run Ryokan on this machine, set `LISTEN_ADDR=127.0.0.1:8979` to use another port. Don't point this copy at your real library or download client, since it grabs and deletes files like any other install.

`cargo t` runs the full test suite with `cargo-nextest`, and you can pass a word after it to run only tests with that word in their name. If you're fixing a bug, include a test that fails without your fix. Tests can't reach the internet, so give them fake responses instead.

GitHub runs the tests and these two checks on every pull request, so run them before you open yours:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --features test-support -- -D warnings
```

## Using AI

AI-written pull requests are fine. If you use a coding agent, have it read the `AGENTS.md` file in the folder it's working in.
