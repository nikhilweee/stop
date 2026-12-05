# rcfile for the caption pane above stop. `c 2 "Title" a b c` shows the title, then the keys
# with the second one lit as the one just pressed, earlier ones plain and later ones dim.
PS1=''
c() {
    local at=$1 title=$2 keys='' i=1
    shift 2
    for k in "$@"; do
        # vhs types ASCII only, so symbols are spelled out and drawn here.
        k=${k//\*/×} k=${k//right/→}
        if ((i == at)); then
            keys+=$'\e[1;30;46m '"$k"$' \e[0m  '
        elif ((i < at)); then
            keys+=" $k   "
        else
            keys+=$'\e[2m '"$k"$' \e[0m  '
        fi
        ((i++))
    done
    printf '\e[H\e[2J\e[1m %s\e[0m\n %s' "$title" "$keys"
}
clear
