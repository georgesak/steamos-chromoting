#!/usr/bin/env bash
# Declarative KEY=VALUE loader for ~/.config/steamos-chromoting/settings.env.
# Never evaluates shell commands/expansions and preserves existing environment overrides.

load_steamos_crd_settings() {
    local settings_file="${1:-${XDG_CONFIG_HOME:-$HOME/.config}/steamos-chromoting/settings.env}"
    [[ -f "$settings_file" ]] || return 0

    local raw_line line key val
    while IFS= read -r raw_line || [[ -n "$raw_line" ]]; do
        line="${raw_line#"${raw_line%%[![:space:]]*}"}"
        line="${line%"${line##*[![:space:]]}"}"
        [[ -z "$line" || "$line" == \#* ]] && continue

        if [[ "$line" == "export "* ]]; then
            line="${line#export }"
            line="${line#"${line%%[![:space:]]*}"}"
        fi

        [[ "$line" == *=* ]] || continue
        key="${line%%=*}"
        val="${line#*=}"

        key="${key%"${key##*[![:space:]]}"}"
        [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue

        # Do not clobber variables already present in the environment
        if [[ -n "${!key+x}" ]]; then
            continue
        fi

        val="${val#"${val%%[![:space:]]*}"}"
        val="${val%"${val##*[![:space:]]}"}"
        if [[ ${#val} -ge 2 ]]; then
            if [[ "${val:0:1}" == '"' && "${val: -1}" == '"' ]]; then
                val="${val:1:${#val}-2}"
            elif [[ "${val:0:1}" == "'" && "${val: -1}" == "'" ]]; then
                val="${val:1:${#val}-2}"
            fi
        fi

        export "$key=$val"
    done < "$settings_file"
}
