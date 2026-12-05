"""Renders the README images with vhs: docs/jobs.png, and docs/demo.gif, a tour of stop with a
caption pane naming each task and lighting each key as it is pressed. Run from the repo root
after `cargo build --release`: `python3 docs/tapes/demo.py`.
"""

import subprocess
import tempfile

# (title, [(label shown, vhs command, pause after)])
STEPS = [
    ("Move through your jobs", [("j", "Down", 0.8), ("k", "Up", 1.2)]),
    ("Read a job's logs full screen", [
        ("tab", "Tab", 0.9), ("enter", "Enter", 1.4), ("k k k", 'Type "kkk"', 1.0),
        ("G", 'Type "G"', 1.0), ("esc", "Escape", 0.8), ("tab", "Tab", 1.0)]),
    ("Filter as you type", [
        ("/", 'Type "/"', 0.5), ("gpu", 'Type "gpu"', 0.9), ("enter", "Enter", 1.4),
        ("esc", "Escape", 1.0)]),
    ("Sort by any column", [
        (">", 'Type ">"', 0.8), (">", 'Type ">"', 0.8), (">", 'Type ">"', 1.0),
        ("i", 'Type "i"', 1.4), ("< < <", 'Type "<<<"', 1.2)]),
    ("Pick columns", [
        ("o", 'Type "o"', 1.0), ("j*9", 'Type "jjjjjjjjj"', 0.6), ("x", 'Type "x"', 0.9),
        ("K*7", 'Type "KKKKKKK"', 1.0), ("esc", "Escape", 1.6)]),
    ("See free CPUs and GPUs per partition", [
        ("right", "Right", 1.6), ("j", "Down", 0.9), ("j", "Down", 0.9), ("tab", "Tab", 0.9),
        ("j j j", 'Type "jjj"', 1.6)]),
]


def caption(at, title, keys):
    """Hidden: hop to the caption pane, redraw it, hop back. None of it is recorded."""
    args = " ".join(f'"{k}"' for k in keys)
    return [
        "Hide",
        "Ctrl+B",
        'Type "o"',
        f'Type@0ms `c {at} "{title}" {args}`',
        "Enter",
        "Ctrl+B",
        'Type "o"',
        "Show",
    ]


def main():
    lines = [
        "Output docs/demo.gif",
        "Source docs/tapes/_look.tape",
        "Hide",
        # A private tmux server with no user config: stop below, the caption pane on top.
        'Type@0ms "export XDG_CONFIG_HOME=$(mktemp -d) PATH=$PWD/target/release:$PATH && '
        "tmux -u -L stop-demo -f /dev/null new-session 'stop --fixtures fixtures' "
        "\\; set status off \\; set pane-border-style fg=colour238 \\; "
        "set pane-active-border-style fg=colour238 \\; "
        "split-window -vb -l 2 'bash --rcfile docs/tapes/caption.sh' \\; select-pane -D\"",
        "Enter",
        "Sleep 2s",
        "Down 5",
        "Sleep 1s",
    ]
    for title, keys in STEPS:
        labels = [k for k, _, _ in keys]
        lines += caption(0, title, labels) + ["Sleep 1.2s"]
        for i, (_, command, pause) in enumerate(keys, 1):
            lines += caption(i, title, labels) + [command, f"Sleep {pause}s"]
    lines += ["Sleep 1s", "Hide", 'Type "q"', 'Type@0ms "tmux -L stop-demo kill-server"', "Enter"]
    # The tape is ~350 lines of the same hide-caption-show pattern, so it is not kept.
    with tempfile.NamedTemporaryFile("w", suffix=".tape") as tape:
        tape.write("\n".join(lines) + "\n")
        tape.flush()
        subprocess.run(["vhs", tape.name], check=True)
    subprocess.run(["vhs", "docs/tapes/screenshots.tape"], check=True)


main()
