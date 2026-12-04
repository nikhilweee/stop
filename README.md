# stop

A `top` for Slurm that shows your jobs and their logs, plus free CPUs and GPUs per partition.

## Install

```bash
cargo install --path .
```

Login nodes rarely have Rust. Build a static Linux binary on your machine and copy it over:

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/stop <login-host>:.local/bin/
```

## Usage

Run `stop` on a login node. From your laptop, use `stop --ssh <login-host>` or set `STOP_SSH_HOST`. This needs key-based ssh.

`stop --fixtures fixtures` runs against a made-up cluster with no Slurm needed. Add `--once` to print the table and exit.

| Key | Action |
| --- | --- |
| `1` `2` or `←` `→` | switch tabs |
| `Tab` | switch panels |
| `j` `k` or `↓` `↑` | move, or scroll logs |
| `G` | follow new log output |
| `r` | refresh |
| `q` | quit |

Run tests with `cargo test` and lint with `cargo clippy --all-targets`.
