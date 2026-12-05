# The still at the top of the README: stop on the fixtures cluster, training job selected.

Source docs/tapes/_look.tape

# An empty config, so nobody's saved columns or toggles show up.
Hide
Type "export XDG_CONFIG_HOME=$(mktemp -d) PATH=$PWD/target/release:$PATH && clear"
Enter
Type "stop --fixtures fixtures"
Enter
Sleep 2s
Down 5
Sleep 1s
Show
Sleep 1s
Screenshot docs/jobs.png
