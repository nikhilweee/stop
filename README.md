# stop

A `top` for Slurm that shows your jobs and their logs, plus free CPUs and GPUs
per partition.

![stop showing a job list, the selected job's details and its logs](docs/jobs.png)

## Install

On a Linux login node, download the static binary into `~/.local/bin`. On an ARM
cluster, use `stop-linux-aarch64` instead.

```bash
mkdir -p ~/.local/bin
curl -fLo ~/.local/bin/stop https://github.com/nikhilweee/stop/releases/latest/download/stop-linux-x86_64
chmod +x ~/.local/bin/stop
```

On a Mac with Apple Silicon:

```bash
brew install nikhilweee/tap/stop
```

Or build from source with `cargo install --git https://github.com/nikhilweee/stop`.

## Tour

![A tour of stop: logs, filtering, sorting, columns and the cluster view](docs/demo.gif)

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
| `<` `>`            | sort by the previous or next column               |
| `i`                | reverse the sort                                  |
| `o`                | pick columns and sort for the table               |
| `/`                | filter rows as you type, `enter` keeps the filter |
| `esc`              | clear the filter                                  |
| `v`                | in full-screen logs, show raw control characters  |
| `w`                | wrap long log lines, or cut them at the edge      |
| `n`                | show or hide log line numbers                     |
| `r`                | refresh                                           |
| `?`                | list every key                                    |
| `q` or `ctrl+c`    | quit                                              |

Click a tab or a row to select it, click a column header to sort by it (again
to reverse), and use the wheel to scroll. To select text, hold Fn while
dragging in macOS Terminal, Option in iTerm2 or Shift in most Linux terminals,
or start with `--no-mouse`.

In the `o` list, `x` shows or hides a column, `J` `K` move it, and `s` sorts by
it (again to reverse). Your columns and sort, and the `c` `w` `n` toggles, are saved to
`~/.config/stop/config.toml`, or under `$XDG_CONFIG_HOME` when it is set. `--once` uses
them too.

## Development

Run tests with `cargo test` and lint with `cargo clippy --all-targets`. To try a
change on a cluster, build a static binary and copy it over:

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/stop <login-host>:.local/bin/
```

The README images come from the made-up fixtures cluster. To render them again,
install [vhs](https://github.com/charmbracelet/vhs) and tmux, then run
`python3 docs/tapes/demo.py` after a release build.

Pushing a `v*` tag runs the tests, builds the Linux and macOS binaries and attaches
them to a GitHub release.
