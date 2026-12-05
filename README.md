# stop

A `top` for Slurm that shows your jobs and their logs, plus free CPUs and GPUs
per partition.

## Install

```bash
cargo install --path .
```

Login nodes rarely have Rust. Build a static Linux binary on your machine and
copy it over:

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/stop <login-host>:.local/bin/
```

## Usage

Run `stop` on a login node. From your laptop, use `stop --ssh <login-host>` or
set `STOP_SSH_HOST`. This needs key-based ssh.

Jobs that ended in the last 24 hours are listed below the queue. Change the
window with `--since 7d`, or start with them hidden using `--since 0`.

`stop --fixtures fixtures` runs against a made-up cluster with no Slurm needed.
Add `--once` to print the table and exit.

| Key                | Action                                            |
| ------------------ | ------------------------------------------------- |
| `1` `2` or `←` `→` | switch tabs                                       |
| `tab`              | switch panels                                     |
| `j` `k` or `↓` `↑` | move, or scroll logs                              |
| `pgup` `pgdn`      | move a full page                                  |
| `g` `G`            | jump to the top of the logs, or follow new output |
| `c`                | show or hide finished jobs                        |
| `enter`            | open the job's logs full screen, `esc` to go back |
| `v`                | in full-screen logs, show raw control characters  |
| `r`                | refresh                                           |
| `?`                | list every key                                    |
| `q` or `ctrl+c`    | quit                                              |

Click a tab or a row to select it, and use the wheel to scroll. To select text,
hold Fn while dragging in macOS Terminal, Option in iTerm2 or Shift in most
Linux terminals, or start with `--no-mouse`.

Run tests with `cargo test` and lint with `cargo clippy --all-targets`.
