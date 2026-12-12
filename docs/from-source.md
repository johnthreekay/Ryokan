# Build from source

This page is for contributing to Ryokan or running pre-release commits from the `dev` branch.

## What you need

- **Rust 1.95 or later**.
- **A C/C++ compiler and `cmake`**.

- (optional) **`cargo-nextest`** for the `cargo t` test shortcut.

## Install the toolchain

Debian or Ubuntu:

```sh
sudo apt install build-essential cmake
```

Fedora:

```sh
sudo dnf install gcc gcc-c++ make cmake
```

Arch:

```sh
sudo pacman -S base-devel cmake
```

macOS, where the first command installs Apple's compiler and is needed only once:

```sh
xcode-select --install
brew install cmake
```

!!! note "macOS builds are untested"
    Ryokan's automated builds and tests run on Linux only, so a native macOS build may work but nothing checks it. On a Mac, including Apple Silicon, use the Docker image. Docker Desktop, OrbStack, and Colima run its arm64 build natively.

Then, on any of them:

```sh
cargo install cargo-nextest --locked
```

## Clone and run

Clone the repository and start Ryokan. `cargo run` serves `http://localhost:8978` and creates `data/ryokan.db` on first run:

```sh
git clone https://github.com/johnthreekay/Ryokan.git
cd Ryokan
cargo run
```

The first build takes a while.

## Run it as a service

Build a release binary with `cargo build --release`. A service needs two folders:

- **The install folder, as the working directory.** Ryokan loads its stylesheets and scripts from the `static` folder in the directory it starts in. If you start it anywhere else, pages load without styling. Either run it from the repository checkout, or copy `target/release/ryokan` and the `static` folder side by side, for example to `/opt/ryokan/ryokan` and `/opt/ryokan/static`.
- **The data folder**, for the database, the encryption key, the caches, and backups. By default it's `data` inside the working directory. Set `RYOKAN_DATA_DIR` to keep it apart from the install, and create it owned by the user Ryokan runs as:

```sh
sudo useradd --system --home-dir /var/lib/ryokan --shell /usr/sbin/nologin ryokan
sudo install -d -o ryokan -g ryokan /var/lib/ryokan
```

Any init system works. The examples below are for Linux.

systemd:

```ini title="/etc/systemd/system/ryokan.service"
[Unit]
Description=Ryokan
After=network-online.target
Wants=network-online.target

[Service]
User=ryokan
Group=ryokan
WorkingDirectory=/opt/ryokan
Environment=RYOKAN_DATA_DIR=/var/lib/ryokan
Environment=RUST_LOG=ryokan=info
ExecStart=/opt/ryokan/ryokan
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

OpenRC:

```sh title="/etc/init.d/ryokan"
#!/sbin/openrc-run
description="Ryokan"
command="/opt/ryokan/ryokan"
command_user="ryokan:ryokan"
command_background=true
pidfile="/run/${RC_SVCNAME}.pid"
directory="/opt/ryokan"
export RYOKAN_DATA_DIR=/var/lib/ryokan
export RUST_LOG=ryokan=info

depend() {
    need net
}
```

runit, as an executable file:

```sh title="/etc/sv/ryokan/run"
#!/bin/sh
exec 2>&1
cd /opt/ryokan || exit 1
export RYOKAN_DATA_DIR=/var/lib/ryokan
export RUST_LOG=ryokan=info
exec chpst -u ryokan:ryokan ./ryokan
```

Without `RUST_LOG=ryokan=info`, Ryokan logs every request at debug level. The OpenRC example discards console output. System → Logs keeps Ryokan's log either way.

To move an existing install's data, stop Ryokan and copy everything from the old `data` folder into the new one, including the hidden `.ryokan-key` file. Then set `RYOKAN_DATA_DIR` and start it. If you skip the copy, Ryokan starts with an empty library. Without the key file, you'll have to link your AniList and MAL accounts again.

## Reset auth

If you forget your password, you can delete the account and create a new one. You'll keep your library, settings and linked accounts.

Create an empty file named `.reset-auth` in the data folder, next to `ryokan.db`, then start Ryokan once with `--reset-auth`. You need both. Ryokan deletes the file once the reset has run.

For Docker, see [Reset auth](docker.md#reset-auth) in the Docker reference.

### From the checkout

1. Stop Ryokan if it's running.
2. Create the file and start Ryokan with the flag:

    ```sh
    touch data/.reset-auth
    cargo run -- --reset-auth
    ```

3. Open Ryokan. It asks you to create a new account.

### As a service

These use the folders from the service examples in [Run it as a service](#run-it-as-a-service).

1. Stop the service.
2. Create the file and start Ryokan by hand:

    ```sh
    sudo -u ryokan touch /var/lib/ryokan/.reset-auth
    cd /opt/ryokan
    sudo -u ryokan env RYOKAN_DATA_DIR=/var/lib/ryokan ./ryokan --reset-auth
    ```

3. Open Ryokan. It asks you to create a new account.
4. Press Ctrl+C in the terminal, then start the service again.

## Tests and lints

The test suite:

```sh
cargo t
```

Formatting, which CI runs first:

```sh
cargo fmt --all -- --check
```

Lints, the way CI runs them:

```sh
cargo clippy --workspace --all-targets --features test-support -- -D warnings
```

## See also

- [Configuration](configuration.md): the Settings sections.
- [Download clients](download-clients.md): per-client setup notes.
- [Docker reference](docker.md): the environment variable table. The `RYOKAN_*` variables work the same way when running from source.

---

*Page last edited: 2026-12-11.*
