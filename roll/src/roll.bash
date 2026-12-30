_roll_complete() {
    local word file prefix candidate
    local -a files
    COMPREPLY=()

    if [[ $2 == *#* ]]; then
        # Bash passes backslash escapes in the current word. Remove them for the lookup.
        IFS= read word <<< "$2" || return 0
        file=${word%#*}
        prefix=${word##*#}
        case $file in
            \'*\'|\"*\") file=${file:1:${#file}-2} ;;
        esac

        while IFS= read -r candidate; do
            COMPREPLY+=("$candidate")
        done < <(command "$1" --complete-sections="$file#$prefix")

        ((${#COMPREPLY[@]} > 0)) && return 0
    fi

    # Let Bash finish the filename. Leave room for a selector on a sectioned file.
    mapfile -t files < <(compgen -f -- "$2")
    if ((${#files[@]} == 1)) && [[ -n $(command "$1" --complete-sections="${files[0]}#") ]]; then
        compopt -o nospace
    fi
}

complete -o default -o filenames -F _roll_complete roll
